# Second Brain Server

A second brain that records you, learns what you learn, and becomes similar to you.
Chat with it from your phone to capture and query a personal markdown vault (Obsidian-compatible, git-tracked); agents in other projects use it over MCP.
This repo builds a single binary, `brain`. The vault is a separate git repo it manages.

```
phone (PWA) ──► brain serve ──► built-in agent in $VAULT_DIR ──► git commit
                    │                 └─ LLM + MCP tools via aiproxy
                    │
                    └─ "+ text" ──► inbox/<timestamp>.md (no LLM)
```

| Path | What |
|---|---|
| `src/main.rs` | The whole server: `init`, `serve`, `tunnel`, `ask`, `lint`, `upgrade`. |
| `src/lint.rs` | Vault structure checks (no LLM). |
| `src/search.rs` | Hybrid search: BM25 full-text + embeddings via aiproxy. |
| `src/fetch.rs` | `brain fetch`: web page → plain text, fenced as untrusted. |
| `src/agent.rs` | The built-in agent: tool loop over the vault, LLM calls through aiproxy. |
| `src/aiproxy.rs` | The aiproxy connection (`AIPROXY_URL`, `AIPROXY_TOKEN`): chat, embeddings, MCP, model list. |
| `src/chats.rs` | Chat transcripts on the server: store, list, rename, delete, and the page's view of them. |
| `src/turn.rs` | One chat turn: the model's context from the transcript, compaction, retry when the context is too long. |
| `src/reminders.rs` | Reminders the agent sets, sent when due. |
| `src/push.rs` | Web Push to the phone (VAPID, RFC 8291 encryption). |
| `src/mcp.rs` | `brain mcp`: MCP server for agents in other projects. |
| `web/` | Chat UI (installable PWA), compiled into the binary. It only draws chats; they're kept on the server. |
| `template/` | Starting files for a new vault, compiled into the binary. `AGENTS.md` holds the librarian rules, `_templates/` the note types. |

## Setup

```sh
cargo build --release                         # → target/release/brain (one file, copy anywhere)
# fully static, runs on any x86_64 Linux (~5MB): cargo build --release --target x86_64-unknown-linux-musl
# Nix: nix build (packages.default, with git, curl and cloudflared on its PATH); Home Manager: add it to home.packages
brain init ~/brain                            # once: create the vault repo
VAULT_DIR=~/brain brain serve                 # listens on 127.0.0.1:8787 (HOST/PORT to change)
VAULT_DIR=~/brain brain tunnel                # same, plus a public https://*.trycloudflare.com URL
```

`serve` and `tunnel` print the URL with the access token, e.g. `https://xyz.trycloudflare.com/?token=…`.
Open that on the phone in Safari, then Share → Add to Home Screen. The page saves the token on the device and asks for it if it's missing.

- `tunnel` uses `cloudflared` from `PATH`, or downloads the official release once to `~/.cache/brain/cloudflared` (Linux amd64/arm64). `cloudflared` is stopped when `brain` exits.
- The quick tunnel URL is random and **changes on every restart**, so re-open the new URL after a restart. For a stable URL, use a named tunnel.

### Named tunnel (stable URL, needs a Cloudflare account + domain)

1. Cloudflare dashboard → Zero Trust → Networks → Tunnels → Create tunnel (cloudflared). Copy the tunnel token.
2. Add a public hostname, e.g. `brain.example.com` → service `http://localhost:8787` (match `PORT`).
3. Run:
   ```sh
   TUNNEL_TOKEN=… TUNNEL_HOSTNAME=brain.example.com VAULT_DIR=~/brain brain tunnel
   ```
   `TUNNEL_TOKEN` switches `brain tunnel` to named mode. `TUNNEL_HOSTNAME` is only used to print the URL. Keep both in `.env`, which is gitignored.
- The server needs `git` on `PATH` and a reachable [aiproxy](https://github.com/awyl/aiproxy), with `BRAIN_MODEL` set (see [The agent](#the-agent)).

### Options (env)

| Var | Effect |
|---|---|
| `VAULT_DIR` | Vault path (required). |
| `HOST` / `PORT` | Bind address, default `127.0.0.1:8787`. |
| `BRAIN_TOKEN` | Access token; default is generated into `$VAULT_DIR/.git/brain-token`. |
| `BRAIN_PUSH` | Backup: after every change the vault is pushed (in the background) to `origin`, or its first remote. No remote: skipped. `BRAIN_PUSH=<remote>` picks one, `BRAIN_PUSH=0` turns it off. Failures are logged, never fatal. |
| `TIDY_AT` | `HH:MM` local time for the daily job (`serve`/`tunnel`): Tidy if the inbox has items, then Profile if notes changed since the last one. |
| `BRAIN_MODEL` | LLM model id via aiproxy (required), e.g. `opencode-go/deepseek-v4.1-flash`. Runs everything except chat replies, whose model the page picks. |
| `TZ` | Time zone for reminders and `TIDY_AT`, e.g. `Asia/Kuala_Lumpur`. Set it if the server's clock isn't on your time. |
| `PUSH_CONTACT` | `mailto:` or `https:` contact sent to push services with each notification (default `mailto:brain@example.com`). |
| `CHAT_COMPACT_AT` | Prompt tokens above which a chat's oldest turns are summarized (default `128000`). |
| `CHAT_KEEP_DAYS` | Chats unused this many days are deleted, checked at start and daily (default `90`; `0` keeps them forever). |
| `AIPROXY_URL` / `AIPROXY_TOKEN` | aiproxy address (default `http://127.0.0.1:8080`) and its bearer token. |
| `BRAIN_EMBED` | aiproxy embedding model for semantic search, e.g. `embeddings-local/bge-small-en-v1.5`. Unset: full-text only. |
| `BRAIN_MCP` | aiproxy MCP servers the agent may use, comma-separated, e.g. `searxng,ctx7` (sent as `X-MCP-Servers`, so `name:token` works too). Unset: none. |
| `AGENT_CMD` / `AGENT_FORMAT` | External agent CLI instead of the built-in one, see below. |
| `TUNNEL_TOKEN` / `TUNNEL_HOSTNAME` | Named tunnel, see below. |

Backup setup, once: create a **private** repo, then `git -C ~/brain remote add origin <url>`. The server's git needs push access (SSH key or credential helper).

## Using it

- `+ anything`: saved raw to `inbox/` instantly, with no LLM call.
- `? anything`: search the vault directly, with no LLM call. Top notes with a snippet each.
- `remember I prefer window seats`: the agent files it and commits.
- `what coffee do I like?`: the agent searches the vault and answers with a source link.
- `tidy the inbox`: runs the Tidy workflow now.

Replies stream in live, in order: text, tool steps (`› Edit me/favorites.md`), more text, then any notes from the server (lint problems, possible duplicates).
The model dropdown picks the model for chat replies (aiproxy's list; the first entry is `BRAIN_MODEL`). Tidy, Profile, lint fixes and summaries always use `BRAIN_MODEL`.

### Chats

Chats live on the server, in `$VAULT_DIR/.git/chats/` (`<id>.jsonl` transcript, `<id>.json` title). They are never committed or pushed: anything worth keeping is filed into notes, so losing a chat loses no facts.

- **Chats** lists them, newest first: tap one to resume it, or rename or delete it. **New** starts a fresh one. After the first reply, `BRAIN_MODEL` gives the chat a short title (until then it shows the first line). Renaming it yourself sticks.
- Each turn resends the whole conversation, tool calls and results included, exactly as before, so the provider's prompt cache covers everything but the new message. One aiproxy session per chat (`x-opencode-session: brain-chat-<id>`). The server logs `prompt tokens, cached` per LLM round to check it.
- **Compaction:** past `CHAT_COMPACT_AT` prompt tokens, or when the provider refuses a request as too long (then it retries once), `BRAIN_MODEL` summarizes the oldest turns. About 20k tokens of the newest messages stay as they are, cut only where a user message starts, so a tool call never loses its result. The summary goes at the end of the system prompt, and a later compaction updates it. That costs one cache miss. The transcript keeps everything, so the page still shows the full chat.
- If the connection drops mid-reply, the server finishes anyway: reopen the chat to see the rest.
- `+` captures show in the chat but never go to the model. With `AGENT_CMD`, the external agent gets the last 6 turns as text instead of the full transcript.

### Reminders

Say "remind me Friday 9am to call the dentist" and the agent sets it (tools `remind`, `reminders` to list or cancel). When due, `brain serve` sends a notification to every subscribed device, checking every 30 s.

- Turn on: **Chats**, then **Turn on notifications**. A test notification confirms it. On iPhone this only works once the app is on the home screen (Share, Add to Home Screen), iOS 16.4+.
- A reminder remembers the chat it was set in. Tapping the notification opens that chat, and the reminder appears there as `⏰ Reminder: …`, so you can answer it in place ("done", "snooze 1 h").
- Pending reminders: `.git/reminders.json`; subscribed devices: `.git/push.json`; the server's push key: `.git/brain-vapid`. None is committed. Deleting `brain-vapid` cuts off every device until it subscribes again.
- A reminder stays pending until a device got it, so one due while the server was down, or before any device subscribed, arrives late instead of never.

Requests run one at a time per vault, via a lock in `.git/brain.lock` that `serve` and cron `ask` share. Anything the agent leaves uncommitted gets an `auto:` commit.

## Vault structure

```
inbox/  me/  notes/  _templates/  _meta/rules.md
```

- Every note in `notes/` has a `type` (`place`, `media`, `product`, `person`, `recipe`, `entity`, `source`, `topic`). Its frontmatter fields come from `_templates/<type>.md`; a `# a | b` comment there lists the allowed values.
- Tags are free-form, lowercase-kebab (`street-food`); `brain tags` lists them with counts. Facts are dated bullets (`- 2026-10-03 · …`). `me/*.md` are hubs linking to notes.
- The vault is its own schema: edit `_templates/` to add types or fields. Put your own agent rules in `_meta/rules.md`.

- `aliases: [..]` (Obsidian's own field) holds other names for the same thing, so the agent finds an existing note instead of creating a second one.

`brain lint` checks every note against that schema: fields, allowed values, tag format, `[[links]]`, filenames, plus warnings for orphan notes, similar tags (`bread`/`breads`, `coffee`/`cofee`) and possible duplicates (same type, plus a shared name/alias/title, one name inside the other, or a near-typo). It exits 1 on errors.
The agent may run `brain lint` itself. Tidy and Restructure use it to find duplicates, and merge the clear ones (`merge X and Y` works in chat too).
After each agent run, `brain` checks the notes that run changed. On problems, the agent gets one round to fix them; anything left is listed under the reply. Possible duplicates are listed too, but never merged without asking.

`brain upgrade` updates an existing vault from the binary's template. It overwrites `AGENTS.md`, `CLAUDE.md` and `.claude/commands/tidy.md`, adds missing files, and never touches anything else. Then send `restructure the vault` to convert old notes.

## The brain

What makes it more than a notebook (see [VISION.md](VISION.md)):
- **Profile:** `me/profile.md` is a generated synthesis of who you are (taste, habits, interests, dislikes). Every claim links its evidence. Gaps go to `me/questions.md`: the **Q** button in the chat lists them, tap one to answer. It's updated by the daily job when notes changed (bullets are kept until a newer fact replaces them), or on "update my profile". The agent reads it for "would I like…" questions.
- **Entities:** creators, cities, cuisines and brands that appear in 2 or more notes get an `entity` page linking them. Lint warns about recurring names without one; Tidy creates them.
- **Why:** when a capture has no reason or feeling, the agent asks one short follow-up and records the answer.
- **Links:** shared URLs are fetched (`brain fetch`). An article becomes a `source` note with an LLM summary and your take; a reference page becomes a linked fact on the thing it's about.
- **Provenance:** your facts are dated bullets in your words. Anything the LLM writes sits under a `(LLM)` heading or in a generated file.

Fetched pages are untrusted input to an agent that can edit the vault. The output is fenced as data and `AGENTS.md` says to ignore instructions in it, but that's mitigation, not a guarantee. The agent can only edit the vault and run git, so the damage is limited to reversible commits.

## Share sheet (iOS Shortcut)

`POST /api/capture` saves to the inbox in one shot, with no LLM call and a plain JSON reply (`{"reply": "Saved to inbox/…"}`). The body is JSON `{"text": "…"}` or raw text, with `Authorization: Bearer <token>`.

Build the shortcut once in the Shortcuts app:
1. New shortcut, name it "Save to brain". In its settings, turn on **Show in Share Sheet**, and accept **Text** and **URLs**.
2. Action **Get Contents of URL**: URL `https://<your host>/api/capture`, Method **POST**.
   - Headers: `Authorization` = `Bearer <token>`.
   - Request Body **JSON**, with key `text` = **Shortcut Input**.
3. Action **Show Notification** with the result (optional).

Then Share → Save to brain from Safari, Photos captions, Notes, or anywhere. It also works from Siri ("Save to brain"), which asks for the text when there's no input.
The quick-tunnel URL changes on every restart, which breaks the shortcut; a named tunnel gives it a stable URL.

## Use it from other projects (MCP)

`brain mcp` is an MCP server on stdio, so agents in any project can consult the brain:

| Tool | What |
|---|---|
| `brain_profile(section?)` | The profile overview (section summaries, subsection names), or one section or `### ` subsection by name (e.g. `Work & tools`, `Rust`). The whole `Work & tools` section opens with `me/agents.md` verbatim: your own agent rules, which the librarian never edits. |
| `brain_search(query)` | Search notes by words and meaning. |
| `brain_note(name)` | One note in full. |
| `brain_remember(text, source?)` | Save a preference, something the user did or learned, **to `inbox/` only**. Tidy files it with its source. |

At `initialize` the server sends instructions (`INSTRUCTIONS` in `src/mcp.rs`): read the profile before taste-dependent decisions, and record preferences, things done and things learned without being asked. Clients that ignore server instructions still see the record rules in `brain_remember`'s description.

Notes tagged `private` are never served: not in search, not by name. The profile never draws on them either.
Whatever an agent reads is sent to that agent's LLM provider.

### Through aiproxy

aiproxy can host it like any other stdio MCP server, so every agent connected to aiproxy gets the brain at `/mcp/brain` (or `brain` in `X-MCP-Servers`), with no per-agent setup. In `aiproxy.yaml`:
```yaml
mcp:
  servers:
    - name: brain
      command: /path/to/brain
      args: [mcp]
      env:
        VAULT_DIR: /home/me/brain
        AIPROXY_URL: http://127.0.0.1:8080          # brain calls back into aiproxy for search embeddings
        BRAIN_EMBED: embeddings-local/bge-small-en-v1.5
```
The child inherits aiproxy's environment, so `AIPROXY_TOKEN` carries over. If aiproxy runs in Docker, the binary and the vault must be mounted into the container.

### Directly

Register it for Claude Code (all projects):
```sh
claude mcp add --scope user brain -e VAULT_DIR=$HOME/brain -- /path/to/brain mcp
```
Claude Code puts the server instructions in its system prompt, so no standing rule is needed.

For pi (1.0+, built-in MCP), add it to `~/.pi/agent/mcp.json`:
```json
{ "mcpServers": { "brain": { "command": "/path/to/brain", "args": ["mcp"], "env": { "VAULT_DIR": "/home/me/brain" }, "exposure": "direct" } } }
```
`exposure: direct` declares the four tools to the model like built-ins, so pi sees `brain_remember`'s record rules. The default (`codemode`) hides them behind scripts. pi lists only the first line of the server instructions in its system prompt; that line carries the rule on its own.

Through aiproxy (`/mcp`, `/mcp/brain`, or pi's aiproxy extension), agents get the tools but not yet the server instructions: aiproxy doesn't forward them. `brain_remember`'s description still carries the record rules.

## Search

`brain search "cozy place for a flat white"` combines two rankings:
- **Full text (BM25):** words in the body, frontmatter values, titles and aliases (counted 3×). Pure Rust, no index.
- **Meaning:** embeddings from aiproxy's `/v1/embeddings` (`BRAIN_EMBED`; aiproxy's `embeddings-local/*` models run on its CPU, no keys). Each note and each fact line gets its own vector, so one old bullet in a long hub like `me/work.md` still surfaces; a hit shows its best 3 matching lines. The vectors live in `$VAULT_DIR/.git/brain-index.json` (never committed) and get updated incrementally after every agent run. `serve` builds the index at startup.

The two lists are merged by reciprocal rank fusion. Each hit shows why it matched (`text 7.0, meaning 0.65`).
The agent uses `brain search` before creating a note (to avoid duplicates) and to answer fuzzy questions.

| Var | Effect |
|---|---|
| `BRAIN_EMBED` | Embedding model id, e.g. `embeddings-local/bge-small-en-v1.5`. Unset: full-text only, no index. Changing it re-embeds the vault once. |
| `BRAIN_MIN_SIM` / `BRAIN_DUP_SIM` | Tuning: the semantic match floor (0.58), and the content similarity that flags a duplicate (0.90). |

Query/passage prefixes and these defaults are picked by model family (`bge`, `e5`, `nomic` in the id); other models get no prefix and the bge defaults.

Small embedding models can't tell "the same book" from "two books on the same topic" by content alone. That's why content duplicates are only flagged for near-copies, and the main defense is searching before creating.

## The agent

The agent is built into `brain` (`src/agent.rs`): a loop that sends the conversation to aiproxy's OpenAI `/v1/chat/completions` and runs the tools the model asks for.
aiproxy holds the provider keys, so `brain` only needs `AIPROXY_URL`, `AIPROXY_TOKEN` and `BRAIN_MODEL`. The model must be one aiproxy serves on the chat-completions surface; aiproxy passes requests through without converting between formats.

| Tool | What |
|---|---|
| `read` / `write` / `edit` | Files inside the vault. Never `.git/`, never `..`. |
| `run` | An argument list, no shell: `git` (no `config`, no `-c`), `grep` and `ls` (no paths outside the vault), `date`, `brain lint\|search\|tags\|fetch`. |
| `batch` | Several of the other tools in one round, run in order, results numbered; saves rounds when steps don't depend on each other. |
| `<server>__<tool>` | aiproxy MCP tools from the servers in `BRAIN_MCP`, e.g. `searxng__search`. If `/mcp` is down, the agent runs without them. |

The system prompt is the vault's `AGENTS.md` plus `_meta/rules.md`. A run stops after 40 rounds.

### External agent CLI

Set `AGENT_CMD` to any agent CLI that reads the prompt from stdin and works in the current directory instead.
Its stdout is streamed to the page line by line, and the whole output is the reply.
`AGENT_CMD=claude` runs Claude Code, isolated from the host user's settings, hooks and MCP servers, with `stream-json` output that `brain` parses (see `CLAUDE_AGENT_CMD` in `src/main.rs`).
`AGENT_FORMAT=claude|text` overrides how output is read; it defaults to `claude` only for `AGENT_CMD=claude`.
The rules live in the vault's `AGENTS.md`, which any agent can read. For tools that look for a different rules file, add a pointer to `AGENTS.md`, the way `CLAUDE.md` does.
Note: `AGENT_CMD` is split on whitespace, so it can't contain quoted arguments. Wrap complex commands in a script.

## Security

Every `/api/` route requires `Authorization: Bearer <token>`. The token comes from `BRAIN_TOKEN`, else is generated once into `$VAULT_DIR/.git/brain-token` (mode 600, never committed). Anyone with the token can read and write the vault and run the agent, so treat the `?token=` URL like a password. To rotate it, delete the file and restart.

See [VISION.md](VISION.md) for the goal and principles, and [BACKLOG.md](BACKLOG.md) for what's next.
