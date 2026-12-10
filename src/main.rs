//! Second brain server: one binary that serves the chat PWA and drives the built-in agent over a vault.
//!
//!   brain init <dir>   create a vault from the embedded template
//!   brain serve        serve the PWA (env: VAULT_DIR, HOST=127.0.0.1, PORT=8787)
//!   brain tunnel       serve + a public Cloudflare tunnel (downloads cloudflared if needed):
//!                      named tunnel if TUNNEL_TOKEN is set (TUNNEL_HOSTNAME for the printed URL), else a quick tunnel
//!   brain ask <msg>    run the agent once (for cron), print the reply
//!   brain search <q>   hybrid full-text + semantic search, top matches with snippets
//!   brain tags         tags in use, with counts
//!   brain fetch <url>  a web page as plain text (for the Link workflow)
//!   brain mcp          MCP server on stdio: profile, search, notes, remember (for agents in other projects)
//!   brain lint         check vault structure against _templates/ (no LLM)
//!   brain upgrade      update an existing vault's managed files from the embedded template
//!
//! The agent is built in (src/agent.rs: a tool loop whose LLM calls go through aiproxy; BRAIN_MODEL required).
//! AGENT_CMD swaps in an external agent CLI instead: it gets the prompt on stdin and runs inside the vault. Its stdout
//! is streamed to the page: parsed as Claude stream-json (AGENT_FORMAT=claude, the default for AGENT_CMD=claude) or as
//! plain text. AGENT_CMD=claude runs Claude Code with the isolated setup in DEFAULT_AGENT_CMD.
//! BRAIN_PUSH=<remote> pushes the vault after every change. TIDY_AT=HH:MM runs the Tidy workflow daily (serve/tunnel).
//! /api/* requires the token from BRAIN_TOKEN or $VAULT_DIR/.git/brain-token (generated on first serve).
//! Chats are kept on the server (src/chats.rs), one transcript per chat; the page only draws them.

mod agent;
mod aiproxy;
mod chats;
mod fetch;
mod lint;
mod mcp;
mod push;
mod reminders;
mod search;
mod turn;

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{env, thread};

use serde_json::{Value, json};
use tiny_http::{Header, Method, Response, Server};

// AGENT_CMD=claude: isolated from the host user's Claude settings, hooks and MCP servers; only the vault's own
// config applies. An argument list, not a string, because `Bash(brain lint:*)` contains a space.
const CLAUDE_AGENT_CMD: &[&str] = &[
    "claude", "-p", "--setting-sources", "project", "--strict-mcp-config", "--permission-mode", "acceptEdits",
    "--allowedTools=Bash(git:*),Bash(grep:*),Bash(ls:*),Bash(date:*),Bash(brain lint:*),Bash(brain search:*),Bash(brain tags:*),Bash(brain fetch:*)",
    "--output-format", "stream-json", "--verbose", "--include-partial-messages",
];

const TIDY_PROMPT: &str = "Run the Tidy workflow in AGENTS.md.";
const PROFILE_PROMPT: &str = "Run the Profile workflow in AGENTS.md.";

const TEMPLATE: &[(&str, &str)] = &[
    ("AGENTS.md", include_str!("../template/AGENTS.md")),
    ("CLAUDE.md", include_str!("../template/CLAUDE.md")),
    (".gitignore", include_str!("../template/.gitignore")),
    (".claude/commands/tidy.md", include_str!("../template/.claude/commands/tidy.md")),
    ("me/preferences.md", include_str!("../template/me/preferences.md")),
    ("me/favorites.md", include_str!("../template/me/favorites.md")),
    ("me/interests.md", include_str!("../template/me/interests.md")),
    ("_templates/place.md", include_str!("../template/_templates/place.md")),
    ("_templates/media.md", include_str!("../template/_templates/media.md")),
    ("_templates/product.md", include_str!("../template/_templates/product.md")),
    ("_templates/person.md", include_str!("../template/_templates/person.md")),
    ("_templates/recipe.md", include_str!("../template/_templates/recipe.md")),
    ("_templates/topic.md", include_str!("../template/_templates/topic.md")),
    ("_templates/entity.md", include_str!("../template/_templates/entity.md")),
    ("_templates/source.md", include_str!("../template/_templates/source.md")),
    ("me/profile.md", include_str!("../template/me/profile.md")),
    ("me/work.md", include_str!("../template/me/work.md")),
    ("me/agents.md", include_str!("../template/me/agents.md")),
    ("_meta/rules.md", include_str!("../template/_meta/rules.md")),
    ("inbox/.gitkeep", ""),
    ("notes/.gitkeep", ""),
];

/// Template files owned by brain: `brain upgrade` overwrites them. Everything else is only added if missing.
const MANAGED: &[&str] = &["AGENTS.md", "CLAUDE.md", ".claude/commands/tidy.md"];

const WEB: &[(&str, &str, &[u8])] = &[
    ("/", "text/html; charset=utf-8", include_bytes!("../web/index.html")),
    ("/manifest.webmanifest", "application/manifest+json", include_bytes!("../web/manifest.webmanifest")),
    ("/icon.svg", "image/svg+xml", include_bytes!("../web/icon.svg")),
    ("/apple-touch-icon.png", "image/png", include_bytes!("../web/apple-touch-icon.png")),
    ("/sw.js", "text/javascript", include_bytes!("../web/sw.js")),
];

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let res = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["init", dir] => init(Path::new(dir)),
        ["serve"] => serve(),
        ["tunnel"] => tunnel(),
        ["ask", msg] => ask_prompt(&vault_dir(), msg).map(|r| println!("{r}")),
        ["lint"] => lint_cmd(&vault_dir()),
        ["fetch", url] => fetch::fetch(url).map(|t| println!("{t}")),
        ["mcp"] => mcp::serve(&vault_dir()),
        ["tags"] => {
            for (tag, n) in lint::Vault::load(&vault_dir()).tag_counts() {
                println!("{n:>4}  {tag}");
            }
            Ok(())
        }
        ["search", q] => search_cmd(&vault_dir(), q, true).map(|r| println!("{r}")),
        ["upgrade"] => upgrade(&vault_dir()),
        _ => Err("usage: brain init <dir> | serve | tunnel | ask <message> | search <query> | tags | fetch <url> | mcp | lint | upgrade".into()),
    };
    if let Err(e) = res {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn vault_dir() -> PathBuf {
    env::var_os("VAULT_DIR").map(PathBuf::from).unwrap_or_else(|| {
        eprintln!("error: set VAULT_DIR");
        std::process::exit(1);
    })
}

fn init(dir: &Path) -> Result<()> {
    if dir.exists() {
        return Err(format!("already exists: {}", dir.display()).into());
    }
    for (rel, content) in TEMPLATE {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, content)?;
    }
    git(dir, &["init", "-q"])?;
    // A service user often has no git identity, and every commit would fail.
    if git_out(dir, &["config", "user.email"]).is_err() {
        git(dir, &["config", "user.name", "brain"])?;
        git(dir, &["config", "user.email", "brain@localhost"])?;
    }
    git(dir, &["add", "-A"])?;
    git(dir, &["commit", "-qm", "init vault"])?;
    println!("vault created at {}", dir.display());
    Ok(())
}

/// Search results as plain text: one `[[note]] title: snippet` line per hit.
fn search_cmd(vault: &Path, query: &str, include_private: bool) -> Result<String> {
    let hits = search::search(vault, query, 8, include_private)?;
    if hits.is_empty() {
        return Ok(format!("No matches for {query:?}."));
    }
    Ok(hits
        .iter()
        .map(|h| {
            let name = Path::new(&h.rel).file_stem().unwrap_or_default().to_string_lossy();
            let dir = if h.rel.starts_with("notes/") { String::new() } else { format!("{} ", h.rel) };
            let more: String = h.lines.iter().skip(1).map(|l| format!("\n    · {l}")).collect();
            format!("[[{name}]] {dir}{}: {}  ({}){more}", h.title, h.lines[0], h.how)
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn lint_cmd(vault: &Path) -> Result<()> {
    let issues = lint::Vault::load(vault).check_all();
    for i in &issues {
        println!("{i}");
    }
    let errors = issues.iter().filter(|i| !i.warn).count();
    println!("lint: {errors} problem(s), {} warning(s)", issues.len() - errors);
    if errors > 0 { Err("lint failed".into()) } else { Ok(()) }
}

fn upgrade(vault: &Path) -> Result<()> {
    let _lock = lock(vault)?;
    let mut written = vec![];
    for (rel, content) in TEMPLATE {
        let path = vault.join(rel);
        let current = fs::read_to_string(&path).ok();
        let action = match current {
            None => "added",
            Some(c) if MANAGED.contains(rel) && c != *content => "updated",
            _ => continue,
        };
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, content)?;
        println!("{action} {rel}");
        written.push(*rel);
    }
    if written.is_empty() {
        println!("already up to date");
        return Ok(());
    }
    // Only what upgrade wrote: the owner's own uncommitted edits stay out of this commit.
    git(vault, &[&["add", "--"], written.as_slice()].concat())?;
    git(vault, &[&["commit", "-qm", "upgrade: vault template", "--"], written.as_slice()].concat())?;
    push(vault);
    println!("committed. To convert existing notes, send: restructure the vault");
    Ok(())
}

struct Config {
    vault: PathBuf,
    host: String,
    port: String,
    token: String,
    tidy_at: Option<chrono::NaiveTime>,
}

impl Config {
    fn from_env() -> Result<Self> {
        let vault = vault_dir();
        let token = token(&vault)?;
        let tidy_at = match env::var("TIDY_AT") {
            Ok(t) => Some(chrono::NaiveTime::parse_from_str(&t, "%H:%M").map_err(|_| format!("TIDY_AT must be HH:MM, got {t:?}"))?),
            Err(_) => None,
        };
        Ok(Config {
            tidy_at,
            host: env::var("HOST").unwrap_or_else(|_| "127.0.0.1".into()),
            port: env::var("PORT").unwrap_or_else(|_| "8787".into()),
            vault,
            token,
        })
    }
}

/// BRAIN_TOKEN, else a random token persisted in .git/ so it survives restarts and is never committed.
fn token(vault: &Path) -> Result<String> {
    if let Ok(t) = env::var("BRAIN_TOKEN") {
        return Ok(t);
    }
    let path = vault.join(".git/brain-token");
    if let Ok(t) = fs::read_to_string(&path) {
        return Ok(t.trim().to_string());
    }
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let t: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    fs::write(&path, &t)?;
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(t)
}

fn serve() -> Result<()> {
    let cfg = Config::from_env()?;
    let server = bind(&cfg)?;
    run(server, cfg);
    Ok(())
}

fn bind(cfg: &Config) -> Result<Server> {
    let server = Server::http(format!("{}:{}", cfg.host, cfg.port)).map_err(|e| e.to_string())?;
    println!("serving on http://{}:{}/?token={}  (vault {})", cfg.host, cfg.port, cfg.token, cfg.vault.display());
    Ok(server)
}

fn run(server: Server, cfg: Config) {
    if let Some(at) = cfg.tidy_at {
        let vault = cfg.vault.clone();
        println!("tidy + profile scheduled daily at {at}");
        thread::spawn(move || daily(&vault, at));
    }
    if search::semantic_enabled() {
        let vault = cfg.vault.clone();
        // Index the vault up front, so the first search doesn't wait.
        thread::spawn(move || match search::update_index(&vault) {
            Ok((v, n)) => eprintln!("search index: {} files ({n} texts embedded)", v.notes.len()),
            Err(e) => eprintln!("search index unavailable (full-text only): {e}"),
        });
    }
    let vault = cfg.vault.clone();
    thread::spawn(move || reminders::watch(&vault));
    // Chats untouched for CHAT_KEEP_DAYS (default 90; 0 keeps them forever) go, checked at start and daily.
    let keep = env::var("CHAT_KEEP_DAYS").ok().and_then(|d| d.parse().ok()).unwrap_or(90);
    if keep > 0 {
        let vault = cfg.vault.clone();
        thread::spawn(move || loop {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
            match chats::prune(&vault, keep, now) {
                0 => {}
                n => eprintln!("chats: deleted {n} unused for {keep}+ days"),
            }
            thread::sleep(std::time::Duration::from_secs(86_400));
        });
    }
    let cfg = std::sync::Arc::new(cfg);
    for req in server.incoming_requests() {
        let cfg = cfg.clone();
        // Agent runs take a while; don't block other requests (the vault lock serializes the work).
        thread::spawn(move || {
            if let Err(e) = handle(req, &cfg) {
                eprintln!("request error: {e}");
            }
        });
    }
}

/// Daily at TIDY_AT: sort the inbox, then refresh the profile.
fn daily(vault: &Path, at: chrono::NaiveTime) {
    loop {
        let now = chrono::Local::now().naive_local();
        let mut next = now.date().and_time(at);
        if next <= now {
            next += chrono::Duration::days(1);
        }
        thread::sleep((next - now).to_std().unwrap_or_default());
        // Each step skips the LLM call when there's nothing to do.
        let pending = fs::read_dir(vault.join("inbox"))
            .map(|d| d.flatten().filter(|e| e.file_name() != ".gitkeep").count())
            .unwrap_or(0);
        if pending == 0 {
            eprintln!("tidy: inbox empty, skipped");
        } else {
            eprintln!("tidy: {pending} inbox item(s)");
            match ask_prompt(vault, TIDY_PROMPT) {
                Ok(reply) => eprintln!("tidy: done\n{reply}"),
                Err(e) => eprintln!("tidy: error: {e}"),
            }
        }
        match profile_stale(vault) {
            Ok(false) => eprintln!("profile: no note changes, skipped"),
            Ok(true) => match ask_prompt(vault, PROFILE_PROMPT) {
                Ok(reply) => eprintln!("profile: done\n{reply}"),
                Err(e) => eprintln!("profile: error: {e}"),
            },
            Err(e) => eprintln!("profile: error: {e}"),
        }
    }
}

/// Notes or hubs changed since me/profile.md was last written.
fn profile_stale(vault: &Path) -> Result<bool> {
    let last = git_out(vault, &["log", "-1", "--format=%H", "--", "me/profile.md"])?;
    if last.is_empty() {
        return Ok(true);
    }
    let changed = git_out(vault, &["diff", "--name-only", &last, "HEAD", "--", "notes", "me"])?;
    Ok(changed.lines().any(|p| p != "me/profile.md"))
}

fn tunnel() -> Result<()> {
    let cfg = Config::from_env()?;
    let target = match cfg.host.as_str() {
        "0.0.0.0" => format!("http://127.0.0.1:{}", cfg.port),
        h => format!("http://{h}:{}", cfg.port),
    };
    let token = cfg.token.clone();
    let server = bind(&cfg)?;
    thread::spawn(move || run(server, cfg));

    // Named tunnel: cloudflared reads TUNNEL_TOKEN from the env itself (keeps it out of `ps`);
    // its hostname → service route lives in the Cloudflare dashboard.
    let named = env::var("TUNNEL_TOKEN").is_ok_and(|t| !t.is_empty());
    let mut cmd = Command::new(cloudflared()?);
    match named {
        true => cmd.args(["tunnel", "--no-autoupdate", "run"]),
        false => cmd.args(["tunnel", "--no-autoupdate", "--url", &target]),
    };
    cmd.stderr(Stdio::piped());
    // Kill cloudflared if brain dies, however it dies (SIGTERM, SIGKILL, crash).
    #[cfg(target_os = "linux")]
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut cmd, || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    // cloudflared logs to stderr; pick out the public URL, keep the rest for when it fails.
    let mut log = Vec::new();
    let mut connected = false;
    for line in BufReader::new(child.stderr.take().unwrap()).lines() {
        let line = line?;
        if named && !connected && line.contains("Registered tunnel connection") {
            connected = true;
            match env::var("TUNNEL_HOSTNAME") {
                Ok(host) => println!("public:  https://{host}/?token={token}"),
                Err(_) => println!("tunnel connected; route your hostname to {target} in the Cloudflare dashboard"),
            }
        } else if let Some(url) = line.split_whitespace().find(|w| w.starts_with("https://") && w.ends_with(".trycloudflare.com")) {
            println!("public:  {url}/?token={token}");
        }
        log.push(line);
    }
    let status = child.wait()?;
    let tail = log[log.len().saturating_sub(10)..].join("\n");
    Err(format!("cloudflared exited ({status}):\n{tail}").into())
}

/// cloudflared from PATH, else a cached download of the official release (Linux only).
fn cloudflared() -> Result<PathBuf> {
    if Command::new("cloudflared").arg("--version").output().is_ok_and(|o| o.status.success()) {
        return Ok("cloudflared".into());
    }
    let bin = cache_dir()?.join("cloudflared");
    if bin.exists() {
        return Ok(bin);
    }
    let arch = match (env::consts::OS, env::consts::ARCH) {
        ("linux", "x86_64") => "amd64",
        ("linux", "aarch64") => "arm64",
        (os, arch) => return Err(format!("no cloudflared download for {os}/{arch}; install it on PATH").into()),
    };
    download(&format!("https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-{arch}"), &bin)?;
    fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    Ok(bin)
}

/// $XDG_CACHE_HOME/brain or ~/.cache/brain: the downloaded cloudflared.
fn cache_dir() -> Result<PathBuf> {
    Ok(env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .ok_or("set HOME or XDG_CACHE_HOME")?
        .join("brain"))
}

/// curl `url` to `dest` atomically (via a .part file), so an interrupted download is never mistaken for a good one.
fn download(url: &str, dest: &Path) -> Result<()> {
    eprintln!("downloading {url}");
    fs::create_dir_all(dest.parent().unwrap())?;
    let tmp = dest.with_extension("part");
    if !Command::new("curl").args(["-fsSL", "-o"]).arg(&tmp).arg(url).status()?.success() {
        return Err(format!("download failed: {url}").into());
    }
    fs::rename(&tmp, dest)?;
    Ok(())
}

fn handle(mut req: tiny_http::Request, cfg: &Config) -> Result<()> {
    let ctype = |v: &str| Header::from_bytes("Content-Type", v).unwrap();
    let json_reply = |v: Value| Response::from_string(v.to_string()).with_header(ctype("application/json"));
    let path = req.url().split('?').next().unwrap_or("/").to_string();
    if path.starts_with("/api/") && !authorized(&req, cfg, &path) {
        return Ok(req.respond(Response::empty(401))?);
    }
    // /api/chats/<id>: one chat.
    if let Some(id) = path.strip_prefix("/api/chats/") {
        if !chats::valid(id) {
            return Ok(req.respond(Response::empty(400))?);
        }
        let res = match req.method() {
            Method::Get => chats::load(&cfg.vault, id).map(|e| json!({ "title": chats::title(&cfg.vault, id), "items": chats::display(&e) })),
            Method::Patch => {
                let mut body = String::new();
                req.as_reader().read_to_string(&mut body)?;
                let title = serde_json::from_str::<Value>(&body)?["title"].as_str().unwrap_or("").to_string();
                chats::rename(&cfg.vault, id, &title).map(|_| json!({ "title": title.trim() }))
            }
            Method::Delete => chats::delete(&cfg.vault, id).map(|_| json!({})),
            _ => return Ok(req.respond(Response::empty(405))?),
        };
        match res {
            Ok(v) => req.respond(json_reply(v))?,
            Err(e) => req.respond(json_reply(json!({ "error": e.to_string() })).with_status_code(500))?,
        }
        return Ok(());
    }
    match (req.method(), path.as_str()) {
        (Method::Get, "/api/chats") => req.respond(json_reply(json!({ "chats": chats::list(&cfg.vault) })))?,
        (Method::Get, "/api/questions") => {
            let text = fs::read_to_string(cfg.vault.join("me/questions.md")).unwrap_or_default();
            let body = json!({ "questions": questions(&text) }).to_string();
            req.respond(Response::from_string(body).with_header(ctype("application/json")))?
        }
        (Method::Get, "/api/models") => {
            let (status, body) = match aiproxy::Proxy::from_env().chat_models() {
                Ok(models) => (200, json!({ "models": models, "default": aiproxy::nonempty("BRAIN_MODEL") })),
                Err(e) => (502, json!({ "error": e.to_string() })),
            };
            req.respond(Response::from_string(body.to_string()).with_status_code(status).with_header(ctype("application/json")))?
        }
        (Method::Get, "/api/push/key") => match push::public_key(&cfg.vault) {
            Ok(key) => req.respond(json_reply(json!({ "key": key })))?,
            Err(e) => req.respond(json_reply(json!({ "error": e.to_string() })).with_status_code(500))?,
        },
        (Method::Post, "/api/push/subscribe") => {
            let mut body = String::new();
            req.as_reader().read_to_string(&mut body)?;
            let res = serde_json::from_str::<Value>(&body).map_err(Into::into).and_then(|sub| push::subscribe(&cfg.vault, &sub));
            match res {
                Ok(new) => {
                    // A new device gets one right away, so the owner sees it works.
                    if new {
                        let ok = push::send_all(&cfg.vault, &json!({ "title": "Brain", "body": "Notifications are on." }));
                        eprintln!("push: device subscribed, test sent to {ok:?}");
                    }
                    req.respond(json_reply(json!({ "new": new })))?
                }
                Err(e) => req.respond(json_reply(json!({ "error": e.to_string() })).with_status_code(400))?,
            }
        }
        (Method::Get, path) => {
            eprintln!("GET {path}{}", if req.url().contains("token=") { " (with ?token=)" } else { "" });
            match WEB.iter().find(|(p, ..)| *p == path || (*p == "/" && path == "/index.html")) {
                Some((_, mime, body)) => req.respond(Response::from_data(*body).with_header(ctype(mime)))?,
                None => req.respond(Response::empty(404))?,
            }
        }
        (Method::Post, "/api/capture") => {
            // For iOS Shortcuts / scripts: one-shot inbox capture, plain JSON reply (no event stream, no LLM).
            let mut body = String::new();
            req.as_reader().read_to_string(&mut body)?;
            // JSON {"text": …}, or the raw body as text.
            let text = match serde_json::from_str::<Value>(&body) {
                Ok(v) => v["text"].as_str().unwrap_or("").to_string(),
                Err(_) => body,
            };
            let (status, reply) = match text.trim() {
                "" => (400, json!({ "error": "empty text" })),
                t => match capture(&cfg.vault, t) {
                    Ok(saved) => (200, json!({ "reply": saved })),
                    Err(e) => (500, json!({ "error": e.to_string() })),
                },
            };
            eprintln!("POST /api/capture {status}");
            req.respond(Response::from_string(reply.to_string()).with_status_code(status).with_header(ctype("application/json")))?
        }
        (Method::Post, "/api/chat") => {
            let mut body = String::new();
            req.as_reader().read_to_string(&mut body)?;
            let body: Value = serde_json::from_str(&body)?;
            let msg = body["message"].as_str().unwrap_or("").trim().to_string();
            let id = body["chat"].as_str().unwrap_or("").to_string();
            if msg.is_empty() || !chats::valid(&id) {
                return Ok(req.respond(Response::empty(400))?);
            }
            eprintln!("POST /api/chat 200");
            // Server-sent events over a hand-written chunked response, flushed per event so
            // progress reaches the phone live. Write errors (phone gone) are ignored: the agent finishes anyway.
            let mut w = req.into_writer();
            w.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\
                Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n")?;
            let mut send = |ev: Value| {
                let data = format!("data: {ev}\n\n");
                let _ = write!(w, "{:x}\r\n{data}\r\n", data.len()).and_then(|_| w.flush());
            };
            // Every event goes live to the page; records and notices are also stored in the chat's transcript.
            let vault = &cfg.vault;
            let mut on = |ev: Event| {
                let store = |v: &Value| {
                    if let Err(e) = chats::append(vault, &id, v) {
                        eprintln!("chat {id}: not saved: {e}");
                    }
                };
                match ev {
                    Event::Delta(t) => send(json!({ "type": "delta", "text": t })),
                    Event::Status(t) => send(json!({ "type": "status", "text": t })),
                    Event::Notice(t) => {
                        store(&json!({ "type": "notice", "text": t }));
                        send(json!({ "type": "notice", "text": t }));
                    }
                    Event::Record(v) => store(&v),
                }
            };
            let model = body["model"].as_str().filter(|m| !m.is_empty());
            let res = match (msg.strip_prefix('+'), msg.strip_prefix('?')) {
                // Captures are shown in the chat but never sent to the model.
                (Some(text), _) => capture(vault, text.trim()).map(|saved| {
                    on(Event::Record(json!({ "type": "aside", "user": msg, "reply": saved })));
                    on(Event::Delta(saved));
                }),
                (_, Some(q)) => search_cmd(vault, q.trim(), true).map(|found| {
                    on(Event::Record(json!({ "role": "user", "content": msg })));
                    on(Event::Record(json!({ "role": "assistant", "content": found })));
                    on(Event::Delta(found));
                }),
                _ => ask(vault, &mut on, |on| {
                    on(Event::Record(json!({ "role": "user", "content": msg })));
                    if agent_cmd().is_none() {
                        return turn::run(vault, &id, model, on);
                    }
                    let prompt = turn::flatten(&turn::context(&chats::load(vault, &id)?).messages);
                    let reply = run_agent(vault, &prompt, model, on)?;
                    on(Event::Record(json!({ "role": "assistant", "content": reply })));
                    Ok(reply)
                })
                .map(|_| ()),
            };
            if let Err(e) = res {
                on(Event::Notice(format!("Error: {e}")));
            }
            // After the first reply, a proper title in place of the first line; tried again next turn if it fails.
            if chats::needs_title(vault, &id) && agent_cmd().is_none() {
                match turn::name(vault, &id) {
                    Ok(t) => send(json!({ "type": "title", "text": t })),
                    Err(e) => eprintln!("chat {id}: no title: {e}"),
                }
            }
            send(json!({ "type": "done" }));
            let _ = w.write_all(b"0\r\n\r\n").and_then(|_| w.flush());
        }
        _ => req.respond(Response::empty(404))?,
    }
    Ok(())
}

/// `Authorization: Bearer <token>`; logs why when not (never the token itself).
fn authorized(req: &tiny_http::Request, cfg: &Config, path: &str) -> bool {
    let auth = req.headers().iter().find(|h| h.field.equiv("Authorization")).map(|h| h.value.as_str());
    if auth.and_then(|a| a.strip_prefix("Bearer ")).is_some_and(|t| same(t, &cfg.token)) {
        return true;
    }
    let why = match auth {
        None => "no Authorization header".to_string(),
        Some(a) => format!("wrong token (got {} chars, want Bearer + {})", a.len(), cfg.token.len()),
    };
    eprintln!("{} {path} 401: {why}", req.method());
    false
}

/// Constant-time string comparison for the token.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Exclusive lock on the vault, shared across processes (serve and cron `ask`).
fn lock(vault: &Path) -> Result<File> {
    let f = File::create(vault.join(".git/brain.lock"))?;
    f.lock()?;
    Ok(f)
}

/// The bullets of me/questions.md (open questions from the Profile workflow), without their evidence links.
fn questions(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.strip_prefix("- "))
        .map(|q| q.rfind(" ([[").map_or(q, |i| &q[..i]).trim().to_string())
        .collect()
}

/// Fast path: write raw text to inbox/ and commit, no LLM.
fn capture(vault: &Path, text: &str) -> Result<String> {
    let mut slug = String::new();
    for c in text.lines().next().unwrap_or("").to_lowercase().chars().take(40) {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = match slug.trim_matches('-') {
        "" => "note",
        s => s,
    };
    let name = format!("{}-{slug}.md", chrono::Local::now().format("%Y-%m-%d-%H%M%S"));
    let _lock = lock(vault)?;
    fs::write(vault.join("inbox").join(&name), format!("{text}\n"))?;
    // No git here (e.g. `brain mcp` in a container): the note stays uncommitted until the server's next commit.
    match git(vault, &["add", &format!("inbox/{name}")]) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(format!("Saved to inbox/{name}")),
        r => r?,
    }
    git(vault, &["commit", "-qm", &format!("inbox: {slug}")])?;
    push(vault);
    Ok(format!("Saved to inbox/{name}"))
}

/// Progress from a running agent: what the page shows live, and what a chat transcript stores.
enum Event {
    /// A piece of reply text.
    Delta(String),
    /// A tool step, e.g. "Edit me/favorites.md".
    Status(String),
    /// A server note after the reply (lint problems left, possible duplicates, an error): shown and stored.
    Notice(String),
    /// A transcript entry (chats.rs): a message as sent to the model, or token usage. Stored, not shown.
    Record(Value),
}

/// `ask` for a single prompt (`brain ask`, Tidy, Profile): the built-in agent or AGENT_CMD, on BRAIN_MODEL.
fn ask_prompt(vault: &Path, prompt: &str) -> Result<String> {
    ask(vault, &mut |_| {}, |on| run_agent(vault, prompt, None, on))
}

/// Run `work` (an agent run) under the vault lock, check what it changed, give the agent one round to fix
/// problems (on BRAIN_MODEL), then commit and push. Returns the reply plus any notices.
fn ask(vault: &Path, on: &mut dyn FnMut(Event), work: impl FnOnce(&mut dyn FnMut(Event)) -> Result<String>) -> Result<String> {
    let _lock = lock(vault)?;
    let before = git_out(vault, &["rev-parse", "HEAD"])?;
    let mut reply = String::new();
    let notice = |reply: &mut String, on: &mut dyn FnMut(Event), text: String| {
        on(Event::Notice(text.clone()));
        *reply = if reply.is_empty() { text } else { format!("{reply}\n\n{text}") };
    };
    match work(on) {
        Ok(r) => reply = r,
        Err(e) => notice(&mut reply, on, e.to_string()),
    }

    let problems = check_changed(vault, &before)?;
    if !problems.is_empty() {
        on(Event::Status(format!("lint: {} problem(s), fixing", problems.len())));
        let fix = format!(
            "The vault checker found problems in files you just changed. Fix exactly these per AGENTS.md, then commit. \
             Reply in one line.\n\n{}",
            problems.join("\n")
        );
        // Only tool steps from the fix round reach the page; the user's reply stays the original one.
        if let Err(e) = run_agent(vault, &fix, None, &mut |ev| if let Event::Status(_) = ev { on(ev) }) {
            eprintln!("lint fix round failed: {e}");
        }
        let left = check_changed(vault, &before)?;
        if !left.is_empty() {
            notice(&mut reply, on, format!("⚠ {} structure problem(s) left:\n{}", left.len(), left.join("\n")));
        }
    }
    // Refresh vectors for what changed, so the duplicate check below sees them too.
    if search::semantic_enabled() {
        if let Err(e) = search::update_index(vault) {
            eprintln!("search index update failed: {e}");
        }
    }
    // Possible duplicates are only flagged, never auto-merged: the owner decides.
    let dups = lint::Vault::load(vault).duplicates(Some(&changed_paths(vault, &before)?));
    if !dups.is_empty() {
        let list: Vec<String> = dups.iter().map(|i| format!("[[{}]] ↔ {}", i.path.trim_start_matches("notes/").trim_end_matches(".md"), i.msg.trim_start_matches("possible duplicate of "))).collect();
        notice(&mut reply, on, format!("Possibly the same thing (say \"merge them\" if so):\n{}", list.join("\n")));
    }

    // Safety net: never leave agent edits uncommitted.
    git(vault, &["add", "-A"])?;
    if !Command::new("git").args(["diff", "--cached", "--quiet"]).current_dir(vault).status()?.success() {
        git(vault, &["commit", "-qm", "auto: uncommitted agent changes"])?;
    }
    push(vault);
    Ok(reply)
}

/// Files changed since `before`: committed, staged, unstaged or new.
fn changed_paths(vault: &Path, before: &str) -> Result<Vec<String>> {
    let changed = git_out(vault, &["diff", "--name-only", before])?;
    let new = git_out(vault, &["ls-files", "--others", "--exclude-standard"])?;
    Ok(changed.lines().chain(new.lines()).map(str::to_string).collect())
}

/// Lint errors (not warnings) in notes changed since `before`.
fn check_changed(vault: &Path, before: &str) -> Result<Vec<String>> {
    let lint = lint::Vault::load(vault);
    let paths = changed_paths(vault, before)?;
    // New or changed notes must be linked from somewhere; old orphans elsewhere don't block.
    let issues = paths.iter().flat_map(|p| lint.check(p)).chain(lint.orphans(&paths, false));
    Ok(issues.filter(|i| !i.warn).map(|i| i.to_string()).collect())
}

/// Run the agent (built in, or AGENT_CMD with the prompt on stdin) in the vault and stream its progress. Caller holds the lock.
/// `model` applies to the built-in agent only; AGENT_CMD picks its own.
fn run_agent(vault: &Path, prompt: &str, model: Option<&str>, on: &mut dyn FnMut(Event)) -> Result<String> {
    let Some(custom) = agent_cmd() else {
        return agent::run(vault, prompt, model, on);
    };
    let claude = match env::var("AGENT_FORMAT") {
        Ok(f) => f == "claude",
        Err(_) => custom == "claude",
    };
    let cmd: Vec<String> = match custom.as_str() {
        "claude" => CLAUDE_AGENT_CMD.iter().map(|s| s.to_string()).collect(),
        c => c.split_whitespace().map(str::to_string).collect(),
    };
    let (program, args) = cmd.split_first().ok_or("AGENT_CMD is empty")?;

    // Put this binary on the agent's PATH so it can run `brain lint`.
    let exe_dir = env::current_exe()?.parent().map(Path::to_path_buf).unwrap_or_default();
    let path = env::join_paths(std::iter::once(exe_dir).chain(env::split_paths(&env::var_os("PATH").unwrap_or_default())))?;
    let mut child = Command::new(program)
        .args(args)
        .env("PATH", path)
        .current_dir(vault)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(prompt.as_bytes())?;
    let stderr = child.stderr.take().unwrap();
    let stderr = thread::spawn(move || {
        let mut s = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut s);
        s
    });

    let mut reply = String::new();
    let mut said_something = false;
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = line?;
        if !claude {
            on(Event::Delta(format!("{line}\n")));
            reply += &line;
            reply.push('\n');
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        match v["type"].as_str() {
            Some("stream_event") => match v["event"]["type"].as_str() {
                Some("message_start") if said_something => on(Event::Delta("\n\n".into())),
                Some("content_block_delta") if v["event"]["delta"]["type"] == "text_delta" => {
                    said_something = true;
                    on(Event::Delta(v["event"]["delta"]["text"].as_str().unwrap_or("").into()));
                }
                _ => {}
            },
            Some("assistant") => {
                for c in v["message"]["content"].as_array().into_iter().flatten().filter(|c| c["type"] == "tool_use") {
                    on(Event::Status(tool_summary(c, vault)));
                }
            }
            Some("result") => reply = v["result"].as_str().unwrap_or("").to_string(),
            _ => {}
        }
    }
    let status = child.wait()?;
    let stderr = stderr.join().unwrap_or_default();
    if status.success() {
        Ok(reply.trim().to_string())
    } else {
        Err(format!("Agent failed ({status}):\n{}", stderr.trim()).into())
    }
}

fn agent_cmd() -> Option<String> {
    env::var("AGENT_CMD").ok().filter(|c| !c.trim().is_empty())
}

/// "Edit me/favorites.md", "Bash git commit -m …": tool name plus its most telling argument.
fn tool_summary(tool: &Value, vault: &Path) -> String {
    let input = &tool["input"];
    let arg = ["file_path", "command", "pattern", "path"].iter().find_map(|k| input[k].as_str()).unwrap_or("");
    let prefix = format!("{}/", vault.display());
    let arg = arg.strip_prefix(&prefix).unwrap_or(arg).lines().next().unwrap_or("");
    let arg: String = arg.chars().take(80).collect();
    format!("{} {arg}", tool["name"].as_str().unwrap_or("tool")).trim_end().to_string()
}

/// BRAIN_PUSH=<remote>: back up the vault after every change. Failure is logged, never fatal.
/// Back up the vault after every change: push to BRAIN_PUSH (default `origin`, else the first remote),
/// in the background so replies don't wait on the network. No remote: silently skipped. BRAIN_PUSH=0: off.
/// Failure is logged, never fatal; the next change pushes everything anyway.
fn push(vault: &Path) {
    let remotes = git_out(vault, &["remote"]).unwrap_or_default();
    let remote = match env::var("BRAIN_PUSH") {
        Ok(r) if r == "0" => return,
        Ok(r) => r,
        Err(_) if remotes.lines().any(|r| r == "origin") => "origin".into(),
        Err(_) => match remotes.lines().next() {
            Some(r) => r.to_string(),
            None => return,
        },
    };
    let vault = vault.to_path_buf();
    thread::spawn(move || {
        // One push at a time: concurrent pushes of the same branch fail with "cannot lock ref".
        // Each pushes HEAD as it is when its turn comes, so the last one always catches up.
        static PUSHING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _turn = PUSHING.lock().unwrap_or_else(|e| e.into_inner());
        let out = Command::new("git").args(["push", "-q", &remote, "HEAD"]).current_dir(&vault).output();
        match out {
            Ok(o) if o.status.success() => {}
            Ok(o) => eprintln!("push to {remote} failed: {}", String::from_utf8_lossy(&o.stderr).lines().next().unwrap_or("")),
            Err(e) => eprintln!("push to {remote} failed: {e}"),
        }
    });
}

fn git_out(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").args(args).current_dir(dir).output()?;
    if !out.status.success() {
        return Err(format!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()).into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn git(dir: &Path, args: &[&str]) -> io::Result<()> {
    let st = Command::new("git").args(args).current_dir(dir).status()?;
    if st.success() { Ok(()) } else { Err(io::Error::other(format!("git {} failed", args.join(" ")))) }
}

#[cfg(test)]
mod tests {
    #[test]
    fn questions_drop_frontmatter_and_evidence() {
        let text = "---\ntags: [me]\nupdated: 2026-10-13\n---\n# Open questions\n\n- how often do you play? ([[badminton]])\n- anything else?\n";
        assert_eq!(super::questions(text), ["how often do you play?", "anything else?"]);
    }
}
