//! Built-in agent: an OpenAI chat-completions tool loop over the vault, with LLM calls routed through aiproxy
//! (https://github.com/awyl/aiproxy). Used when AGENT_CMD is unset.
//!
//!   BRAIN_MODEL     model id, required, e.g. `opencode-go/deepseek-v4.1-flash` (must be on the chat-completions surface)
//!   BRAIN_MCP       aiproxy MCP servers to offer as tools (its X-MCP-Servers header, e.g. `searxng,ctx7`); unset = none
//!
//! Local tools: read/write/edit files inside the vault (never .git/), and `run` for an allowlist of commands,
//! executed without a shell; `batch` runs several of these in one round. This is the agent's whole reach: fetched
//! pages are untrusted input.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::env;

use serde_json::{Value, json};

use crate::aiproxy::{Proxy, nonempty};
use crate::{Event, Result};

const MAX_ROUNDS: usize = 40;
/// Tool output beyond this is cut, so one big file or grep can't blow the context.
const MAX_OUTPUT: usize = 30_000;

pub struct Llm {
    pub proxy: Proxy,
    pub model: String,
    pub mcp: Option<String>,
    /// Sent as `x-opencode-session`: OpenCode Go requires it and keys its prompt cache on it (one per chat, see turn.rs).
    pub session: String,
}

impl Llm {
    pub fn from_env() -> Result<Self> {
        Ok(Llm {
            proxy: Proxy::from_env(),
            model: nonempty("BRAIN_MODEL").ok_or("set BRAIN_MODEL (e.g. opencode-go/deepseek-v4.1-flash), or AGENT_CMD")?,
            mcp: nonempty("BRAIN_MCP"),
            session: format!("brain-{}-{}", std::process::id(), chrono::Local::now().timestamp_millis()),
        })
    }

    fn post(&self, path: &str, body: &Value) -> Result<ureq::Body> {
        let mut headers = vec![("x-opencode-session", self.session.as_str()), ("x-opencode-client", "brain")];
        if let Some(m) = &self.mcp {
            headers.push(("X-MCP-Servers", m));
        }
        self.proxy.post(path, body, &headers)
    }

    fn mcp_call(&self, method: &str, params: Value) -> Result<Value> {
        let v: Value = serde_json::from_reader(self.post("/mcp", &json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))?.into_reader())?;
        match v.get("error") {
            Some(e) => Err(format!("mcp {method}: {}", e["message"].as_str().unwrap_or("error")).into()),
            None => Ok(v["result"].clone()),
        }
    }
}

/// Run the agent with `prompt` until it answers without tool calls. Caller holds the vault lock.
/// `model` overrides BRAIN_MODEL for this run (the chat's pick); None = BRAIN_MODEL.
pub fn run(vault: &Path, prompt: &str, model: Option<&str>, on: &mut dyn FnMut(Event)) -> Result<String> {
    let mut llm = Llm::from_env()?;
    if let Some(m) = model {
        llm.model = m.to_string();
    }
    run_with(&llm, vault, &mut vec![json!({ "role": "user", "content": prompt })], None, on)
}

/// Continue `messages` (the conversation, without the system prompt) until the model answers without tool calls,
/// and return that answer. Each message it adds, and each round's token use, also goes to `on` as Event::Record:
/// an assistant message only together with its tool results, so a stored transcript never has a call without a result.
/// `summary`: earlier turns compacted away (turn.rs), appended to the system prompt.
pub fn run_with(llm: &Llm, vault: &Path, messages: &mut Vec<Value>, summary: Option<&str>, on: &mut dyn FnMut(Event)) -> Result<String> {
    let mut tools = local_tools();
    if llm.mcp.is_some() {
        // MCP being down shouldn't stop note-taking: run without those tools.
        match llm.mcp_call("tools/list", json!({})) {
            Ok(r) => tools.extend(r["tools"].as_array().into_iter().flatten().map(|t| {
                json!({ "type": "function", "function": { "name": t["name"], "description": t["description"], "parameters": t["inputSchema"] } })
            })),
            Err(e) => eprintln!("agent: MCP tools unavailable: {e}"),
        }
    }
    let mut system = system_prompt(vault);
    if let Some(s) = summary {
        system += &format!("\n\n# Earlier in this chat (summary)\n\n{s}");
    }
    let system = json!({ "role": "system", "content": system });
    for _ in 0..MAX_ROUNDS {
        let all: Vec<&Value> = std::iter::once(&system).chain(messages.iter()).collect();
        let body = json!({ "model": llm.model, "messages": all, "tools": tools, "stream": true, "stream_options": { "include_usage": true } });
        let (text, calls, usage) = stream(llm.post("/v1/chat/completions", &body)?, &mut |t| on(Event::Delta(t.into())))?;
        if let Some(u) = usage {
            let (prompt, cached) = (u["prompt_tokens"].as_u64().unwrap_or(0), u["prompt_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0));
            eprintln!("llm {}: {prompt} prompt tokens, {cached} cached", llm.model);
            on(Event::Record(json!({ "type": "usage", "prompt": prompt, "cached": cached })));
        }
        if calls.is_empty() {
            let reply = json!({ "role": "assistant", "content": text });
            on(Event::Record(reply.clone()));
            messages.push(reply);
            return Ok(text.trim().to_string());
        }
        let mut round = vec![json!({ "role": "assistant", "content": text, "tool_calls": calls })];
        for c in &calls {
            let name = c["function"]["name"].as_str().unwrap_or("");
            let args: Value = serde_json::from_str(c["function"]["arguments"].as_str().unwrap_or("{}")).unwrap_or(json!({}));
            let out = exec(llm, vault, name, &args, on);
            round.push(json!({ "role": "tool", "tool_call_id": c["id"], "content": truncate(out, MAX_OUTPUT) }));
        }
        for m in round {
            on(Event::Record(m.clone()));
            messages.push(m);
        }
    }
    Err(format!("agent stopped after {MAX_ROUNDS} rounds without a final answer").into())
}

/// One tool call, as text for the model: errors are results too, so it can correct itself.
fn exec(llm: &Llm, vault: &Path, name: &str, args: &Value, on: &mut dyn FnMut(Event)) -> String {
    if name == "batch" {
        return batch(llm, vault, args, on);
    }
    on(Event::Status(summary(name, args)));
    // The chat this turn belongs to (turn.rs names the session after it), so a reminder can come back to it.
    let chat = llm.session.strip_prefix("brain-chat-");
    match local(vault, chat, name, args) {
        Some(r) => r,
        None => mcp_tool(llm, name, args),
    }
    .unwrap_or_else(|e| format!("Error: {e}"))
}

/// Several calls in one round, run in order; each result is labelled and gets an equal share of the output limit.
fn batch(llm: &Llm, vault: &Path, args: &Value, on: &mut dyn FnMut(Event)) -> String {
    let calls = args["calls"].as_array().map(Vec::as_slice).unwrap_or_default();
    if calls.is_empty() {
        return "Error: `calls` must be a non-empty list of {tool, args}".into();
    }
    let share = MAX_OUTPUT / calls.len();
    let parts: Vec<String> = calls
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let (name, args) = (c["tool"].as_str().unwrap_or(""), &c["args"]);
            let out = if name == "batch" { "Error: batch can't contain batch".into() } else { exec(llm, vault, name, args, on) };
            format!("## {}. {}\n{}", i + 1, summary(name, args), truncate(out, share))
        })
        .collect();
    parts.join("\n\n")
}

/// One call without tools: the conversation in `text` condensed so the chat can go on without it.
/// `previous`: the summary from an earlier compaction, which this one replaces.
pub fn summarize(llm: &Llm, previous: Option<&str>, text: &str) -> Result<String> {
    let mut prompt = String::from(
        "Summarize this conversation so it can continue without it. Keep: what the user wants and decided, facts they \
         stated (in their words), what was looked up or changed in the vault (file paths), and anything still open. \
         Short bullets, no preamble.",
    );
    if let Some(p) = previous {
        prompt += &format!("\n\n# Previous summary (update it)\n\n{p}");
    }
    prompt += &format!("\n\n# Conversation\n\n{text}");
    complete(llm, &prompt)
}

/// One prompt, one answer, no tools.
pub fn complete(llm: &Llm, prompt: &str) -> Result<String> {
    let body = json!({ "model": llm.model, "messages": [{ "role": "user", "content": prompt }], "stream": true });
    let (text, ..) = stream(llm.post("/v1/chat/completions", &body)?, &mut |_| {})?;
    Ok(text.trim().to_string())
}

/// AGENTS.md is the librarian's rulebook; _meta/rules.md holds the owner's own additions.
fn system_prompt(vault: &Path) -> String {
    let read = |p| fs::read_to_string(vault.join(p)).unwrap_or_default();
    format!(
        "{}\n\n# Owner's rules (_meta/rules.md)\n\n{}\n\n# Tools\n\nYou work in the vault through tools; paths are relative to the vault root. \
         Shell commands go through `run` as an argument list (no shell: no pipes, globs or quotes). Steps that don't depend on each other go in one round: several tool \
         calls at once, or one `batch` call. Today is {}.",
        read("AGENTS.md"),
        read("_meta/rules.md"),
        chrono::Local::now().format("%Y-%m-%d (%A)"),
    )
}

/// Read an OpenAI SSE stream: text deltas go to `on`; tool calls are assembled from their fragments;
/// `usage` comes in the last chunk when the request asked for it (stream_options.include_usage).
fn stream(body: ureq::Body, on: &mut dyn FnMut(&str)) -> Result<(String, Vec<Value>, Option<Value>)> {
    let mut text = String::new();
    let mut calls: Vec<Value> = vec![];
    let mut usage = None;
    for line in BufReader::new(body.into_reader()).lines() {
        let line = line?;
        let Some(data) = line.strip_prefix("data:").map(str::trim) else { continue };
        if data == "[DONE]" {
            break;
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else { continue };
        if let Some(e) = v.get("error") {
            return Err(format!("LLM error: {e}").into());
        }
        if v["usage"].is_object() {
            usage = Some(v["usage"].clone());
        }
        let delta = &v["choices"][0]["delta"];
        if let Some(t) = delta["content"].as_str().filter(|t| !t.is_empty()) {
            text += t;
            on(t);
        }
        for tc in delta["tool_calls"].as_array().into_iter().flatten() {
            let i = tc["index"].as_u64().unwrap_or(calls.len() as u64) as usize;
            if i >= calls.len() {
                calls.resize(i + 1, json!({ "type": "function", "id": "", "function": { "name": "", "arguments": "" } }));
            }
            let c = &mut calls[i];
            if let Some(id) = tc["id"].as_str() {
                c["id"] = id.into();
            }
            for k in ["name", "arguments"] {
                if let Some(s) = tc["function"][k].as_str() {
                    c["function"][k] = format!("{}{s}", c["function"][k].as_str().unwrap_or("")).into();
                }
            }
        }
    }
    Ok((text, calls, usage))
}

fn local_tools() -> Vec<Value> {
    let tool = |name: &str, desc: &str, props: Value, required: &[&str]| {
        json!({ "type": "function", "function": { "name": name, "description": desc,
            "parameters": { "type": "object", "properties": props, "required": required } } })
    };
    let s = json!({ "type": "string" });
    vec![
        tool("read", "Read a file in the vault.", json!({ "path": s }), &["path"]),
        tool("write", "Create or overwrite a file in the vault.", json!({ "path": s, "content": s }), &["path", "content"]),
        tool(
            "edit",
            "Replace `old` with `new` in a vault file. `old` must occur exactly once; include enough context.",
            json!({ "path": s, "old": s, "new": s }),
            &["path", "old", "new"],
        ),
        tool(
            "run",
            "Run a command in the vault root, as an argument list without a shell, e.g. [\"git\", \"commit\", \"-m\", \"capture: coffee\"]. \
             Allowed: git, grep, ls, date, brain lint|search|tags|fetch.",
            json!({ "argv": { "type": "array", "items": s } }),
            &["argv"],
        ),
        tool(
            "remind",
            "Set a reminder: a notification on the owner's phone at `at`, local time as \"YYYY-MM-DD HH:MM\". \
             For a relative time (\"in 2 hours\") run `date` first. `text` is what the notification says.",
            json!({ "at": s, "text": s }),
            &["at", "text"],
        ),
        tool("reminders", "List pending reminders. With `cancel` (an id from the list), cancel that one first.", json!({ "cancel": s }), &[]),
        tool(
            "batch",
            "Run several tool calls in one step, in order, e.g. [{\"tool\": \"read\", \"args\": {\"path\": \"me/work.md\"}}, \
             {\"tool\": \"run\", \"args\": {\"argv\": [\"brain\", \"search\", \"coffee\"]}}]. Any tool except batch. Returns each result, numbered.",
            json!({ "calls": { "type": "array", "items": { "type": "object",
                "properties": { "tool": s, "args": { "type": "object" } }, "required": ["tool", "args"] } } }),
            &["calls"],
        ),
    ]
}

/// A local tool's result, or None if `name` isn't local (then it's an MCP tool).
fn local(vault: &Path, chat: Option<&str>, name: &str, args: &Value) -> Option<Result<String>> {
    ["read", "write", "edit", "run", "remind", "reminders"].contains(&name).then(|| local_tool(vault, chat, name, args))
}

fn local_tool(vault: &Path, chat: Option<&str>, name: &str, args: &Value) -> Result<String> {
    let arg = |k: &str| args[k].as_str().ok_or_else(|| format!("missing argument {k:?}"));
    match name {
            "read" => Ok(fs::read_to_string(vault_path(vault, arg("path")?)?)?),
            "write" => {
                let path = vault_path(vault, arg("path")?)?;
                fs::create_dir_all(path.parent().unwrap())?;
                fs::write(&path, arg("content")?)?;
                Ok("ok".into())
            }
            "edit" => {
                let path = vault_path(vault, arg("path")?)?;
                let (old, text) = (arg("old")?, fs::read_to_string(&path)?);
                match text.matches(old).count() {
                    1 => fs::write(&path, text.replacen(old, arg("new")?, 1))?,
                    0 => return Err("`old` not found".into()),
                    n => return Err(format!("`old` occurs {n} times; add context to make it unique").into()),
                }
                Ok("ok".into())
            }
            "run" => {
                let argv: Vec<String> = args["argv"].as_array().into_iter().flatten().filter_map(|a| a.as_str().map(String::from)).collect();
                allowed(&argv)?;
                let program = match argv[0].as_str() {
                    "brain" => env::current_exe()?,
                    p => PathBuf::from(p),
                };
                let out = Command::new(program).args(&argv[1..]).current_dir(vault).output()?;
                let mut s = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
                if !out.status.success() {
                    s += &format!("\n[{}]", out.status);
                }
                Ok(s)
            }
            "remind" => crate::reminders::add(vault, arg("at")?, arg("text")?, chat, chrono::Local::now()),
            "reminders" => crate::reminders::list(vault, args["cancel"].as_str().filter(|c| !c.is_empty())),
            _ => unreachable!(),
        }
}

fn mcp_tool(llm: &Llm, name: &str, args: &Value) -> Result<String> {
    let r = llm.mcp_call("tools/call", json!({ "name": name, "arguments": args }))?;
    let text: Vec<&str> = r["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect();
    let text = text.join("\n");
    if r["isError"] == true { Err(text.into()) } else { Ok(text) }
}

/// A path inside the vault: relative (or absolute under the vault), no `..`, never into .git/ (hooks, config).
fn vault_path(vault: &Path, p: &str) -> Result<PathBuf> {
    let rel = Path::new(p).strip_prefix(vault).unwrap_or(Path::new(p));
    let ok = rel.components().all(|c| matches!(c, Component::Normal(n) if n != ".git") || c == Component::CurDir);
    if !ok || rel.as_os_str().is_empty() {
        return Err(format!("path must be inside the vault and outside .git/: {p}").into());
    }
    Ok(vault.join(rel))
}

/// The command allowlist. git can't set config (aliases and hooks run arbitrary commands);
/// grep and ls can't reach outside the vault.
fn allowed(argv: &[String]) -> Result<()> {
    let a: Vec<&str> = argv.iter().map(String::as_str).collect();
    let ok = match a[..] {
        ["git", ref rest @ ..] => !rest.iter().any(|x| *x == "config" || x.starts_with("-c") || x.starts_with("--config") || x.starts_with("--exec-path")),
        ["grep" | "ls", ref rest @ ..] => !rest.iter().any(|x| x.contains("..") || x.starts_with('/') || x.contains("=/")),
        ["date", ..] => true,
        ["brain", "lint" | "search" | "tags" | "fetch", ..] => true,
        _ => false,
    };
    if ok { Ok(()) } else { Err(format!("not allowed: {}", a.join(" ")).into()) }
}

/// "Edit me/favorites.md", "Run git commit -m …": the step as the page shows it.
pub(crate) fn summary(name: &str, args: &Value) -> String {
    let arg = match &args["argv"] {
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "),
        _ => args["path"].as_str().or(args["query"].as_str()).or(args["text"].as_str()).unwrap_or("").to_string(),
    };
    let arg: String = arg.lines().next().unwrap_or("").chars().take(80).collect();
    let mut name = name.to_string();
    if let Some(f) = name.get_mut(..1) {
        f.make_ascii_uppercase();
    }
    format!("{name} {arg}").trim_end().to_string()
}

fn truncate(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s += "\n[output truncated]";
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn paths_stay_in_vault() {
        let v = Path::new("/v");
        assert_eq!(vault_path(v, "notes/a.md").unwrap(), Path::new("/v/notes/a.md"));
        assert_eq!(vault_path(v, "/v/notes/a.md").unwrap(), Path::new("/v/notes/a.md"));
        assert_eq!(vault_path(v, "./me/x.md").unwrap(), Path::new("/v/./me/x.md"));
        for bad in ["../x", "/etc/passwd", ".git/hooks/pre-commit", "notes/../../x", ""] {
            assert!(vault_path(v, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn command_allowlist() {
        let ok = |s: &str| allowed(&s.split(' ').map(String::from).collect::<Vec<_>>()).is_ok();
        assert!(ok("git commit -m x") && ok("grep -ri coffee notes") && ok("brain lint") && ok("date"));
        for bad in ["rm -rf .", "git config alias.x !sh", "git -c core.hooksPath=x commit", "grep -r key /etc", "ls ..", "brain serve", "sh -c ls"] {
            assert!(!ok(bad), "{bad}");
        }
    }

    /// One `batch` call runs several tools in order; each result is labelled; batch can't nest.
    #[test]
    fn batch_runs_calls_in_order() {
        let vault = env::temp_dir().join(format!("brain-batch-test-{}", std::process::id()));
        fs::create_dir_all(&vault).unwrap();
        let llm = Llm { proxy: Proxy { url: "http://127.0.0.1:1".into(), token: None }, model: "m".into(), mcp: None, session: "s".into() };
        let args = json!({ "calls": [
            { "tool": "write", "args": { "path": "inbox/a.md", "content": "A" } },
            { "tool": "read", "args": { "path": "inbox/a.md" } },
            { "tool": "batch", "args": { "calls": [] } },
        ]});
        let mut events = vec![];
        let out = exec(&llm, &vault, "batch", &args, &mut |e| if let Event::Status(t) = e { events.push(t) });
        assert_eq!(out, "## 1. Write inbox/a.md\nok\n\n## 2. Read inbox/a.md\nA\n\n## 3. Batch\nError: batch can't contain batch");
        assert_eq!(events, ["Write inbox/a.md", "Read inbox/a.md"]);
        assert!(exec(&llm, &vault, "batch", &json!({}), &mut |_| {}).starts_with("Error:"));
        fs::remove_dir_all(&vault).unwrap();
    }

    /// Full loop against a fake aiproxy: round 1 calls `write`, round 2 answers.
    #[test]
    fn loop_runs_tools_then_answers() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        thread::spawn(move || {
            let rounds = [
                r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"write","arguments":"{\"path\":\"inbox/t.md\","}}]}}]}"#.to_string()
                    + "\n\n"
                    + r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"content\":\"hi\"}"}}]}}]}"#
                    + "\n\ndata: [DONE]\n\n",
                r#"data: {"choices":[{"delta":{"content":"Saved "}}]}"#.to_string() + "\n\n" + r#"data: {"choices":[{"delta":{"content":"it."}}]}"#
                    + "\n\n" + r#"data: {"choices":[],"usage":{"prompt_tokens":900,"prompt_tokens_details":{"cached_tokens":800}}}"# + "\n\ndata: [DONE]\n\n",
            ];
            for (mut req, body) in server.incoming_requests().zip(rounds) {
                let mut sent = String::new();
                req.as_reader().read_to_string(&mut sent).unwrap();
                assert!(sent.contains("\"model\":\"m\"") && sent.contains("\"include_usage\":true"));
                assert!(sent.contains("# Earlier in this chat (summary)\\n\\nS"));
                req.respond(tiny_http::Response::from_string(body)).unwrap();
            }
        });
        let vault = env::temp_dir().join(format!("brain-agent-test-{}", std::process::id()));
        fs::create_dir_all(&vault).unwrap();
        let llm = Llm { proxy: Proxy { url, token: None }, model: "m".into(), mcp: None, session: "s".into() };
        let (mut events, mut records) = (vec![], vec![]);
        let mut messages = vec![json!({ "role": "user", "content": "save hi" })];
        let reply = run_with(&llm, &vault, &mut messages, Some("S"), &mut |e| match e {
            Event::Delta(t) | Event::Status(t) | Event::Notice(t) => events.push(t),
            Event::Record(v) => records.push(v),
        })
        .unwrap();
        assert_eq!(reply, "Saved it.");
        assert_eq!(fs::read_to_string(vault.join("inbox/t.md")).unwrap(), "hi");
        assert_eq!(events, ["Write inbox/t.md", "Saved ", "it."]);
        // Recorded in order: the call with its result, then usage and the answer. `messages` grew by the same.
        let roles: Vec<&str> = records.iter().map(|r| r["role"].as_str().or(r["type"].as_str()).unwrap()).collect();
        assert_eq!(roles, ["assistant", "tool", "usage", "assistant"]);
        assert_eq!(records[2], json!({ "type": "usage", "prompt": 900, "cached": 800 }));
        assert_eq!(messages.len(), 4);
        fs::remove_dir_all(&vault).unwrap();
    }
}
