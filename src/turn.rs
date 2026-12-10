//! One chat turn: rebuild the model's context from the transcript (chats.rs), compact it when it grows too big,
//! run the agent, and retry once after compacting if the provider refuses the request as too long.
//!
//! Compaction follows rig/pi: keep about KEEP_TOKENS of the newest messages as they are, cutting only where a user
//! message starts (a tool call never loses its result), and have BRAIN_MODEL summarize everything before. A later
//! compaction updates the previous summary. It runs when the last round used more than CHAT_COMPACT_AT prompt tokens
//! (env, default 128000). The summary goes at the end of the system prompt: one cache miss, then the prefix is stable again.

use std::path::Path;

use serde_json::{Value, json};

use crate::agent::{self, Llm};
use crate::aiproxy::nonempty;
use crate::{Event, Result, chats};

const COMPACT_AT: u64 = 128_000;
const KEEP_TOKENS: usize = 20_000;
/// No tokenizer here: about 4 characters per token is close enough for choosing where to cut.
const CHARS_PER_TOKEN: usize = 4;
/// Per tool result in the text the summarizer reads.
const SUMMARY_TOOL_CHARS: usize = 2_000;
/// For AGENT_CMD, which gets one prompt: how many recent turns go along, and how much of each.
const HISTORY_TURNS: usize = 6;
const HISTORY_CHARS: usize = 1500;
/// How much of the chat's start the title is made from.
const TITLE_START_CHARS: usize = 3_000;

/// What the model sees of a chat.
pub struct Context {
    /// Messages after the last compaction; notices appended to the reply they follow.
    pub messages: Vec<Value>,
    /// The summary of everything before them.
    pub summary: Option<String>,
    /// Prompt tokens of the last LLM round since the last compaction.
    pub tokens: u64,
    /// Index of `messages[0]` among all messages of the chat.
    pub base: usize,
}

pub fn context(entries: &[Value]) -> Context {
    let (mut all, mut summary, mut keep_from, mut tokens) = (Vec::<Value>::new(), None, 0, 0);
    for e in entries {
        if e.get("role").is_some() {
            all.push(e.clone());
            continue;
        }
        match e["type"].as_str() {
            Some("notice") => {
                if let Some(last) = all.last_mut().filter(|m| m["role"] == "assistant") {
                    last["content"] = format!("{}\n\n{}", last["content"].as_str().unwrap_or(""), e["text"].as_str().unwrap_or("")).into();
                }
            }
            Some("usage") => tokens = e["prompt"].as_u64().unwrap_or(0),
            Some("compaction") => {
                summary = e["summary"].as_str().map(str::to_string);
                keep_from = e["keep_from"].as_u64().unwrap_or(0) as usize;
                tokens = 0;
            }
            _ => {}
        }
    }
    let base = keep_from.min(all.len());
    Context { messages: all.split_off(base), summary, tokens, base }
}

/// Where to cut so about `keep` characters of the newest messages stay: the first user message at or after
/// the point where they add up. None when there's nothing before that point to summarize.
/// ponytail: a single huge turn has no user message to cut at, so it can't be compacted; cutting before an
/// assistant message would need a synthetic user message first (some providers require one), add it if that bites.
fn cut(messages: &[Value], keep: usize) -> Option<usize> {
    let mut size = 0;
    let mut from = messages.len();
    while from > 0 && size < keep {
        from -= 1;
        size += messages[from].to_string().len();
    }
    (from..messages.len()).find(|&i| i > 0 && messages[i]["role"] == "user")
}

/// Messages as plain text for the summarizer, tool results shortened.
fn as_text(messages: &[Value]) -> String {
    let mut out = String::new();
    for m in messages {
        let content = m["content"].as_str().unwrap_or("");
        match m["role"].as_str().unwrap_or("") {
            "tool" => out += &format!("[result] {}\n", content.chars().take(SUMMARY_TOOL_CHARS).collect::<String>()),
            role => {
                if !content.is_empty() {
                    out += &format!("{role}: {content}\n");
                }
                for c in m["tool_calls"].as_array().into_iter().flatten() {
                    out += &format!("[{} {}]\n", c["function"]["name"].as_str().unwrap_or(""), c["function"]["arguments"].as_str().unwrap_or(""));
                }
            }
        }
    }
    out
}

/// The provider refused the request because the context is too long.
fn overflow(err: &str) -> bool {
    let e = err.to_lowercase();
    ["context length", "context_length", "context window", "maximum context", "too long", "too many tokens"].iter().any(|s| e.contains(s))
}

/// Summarize the oldest messages if the chat has grown past `limit` tokens (or `force`). Records the compaction.
fn compact(llm: &Llm, entries: &[Value], limit: u64, force: bool, on: &mut dyn FnMut(Event)) -> Result<bool> {
    let ctx = context(entries);
    if !force && ctx.tokens <= limit {
        return Ok(false);
    }
    let Some(at) = cut(&ctx.messages, KEEP_TOKENS * CHARS_PER_TOKEN) else { return Ok(false) };
    on(Event::Status("Summarizing earlier conversation".into()));
    let summary = agent::summarize(llm, ctx.summary.as_deref(), &as_text(&ctx.messages[..at]))?;
    on(Event::Record(json!({ "type": "compaction", "summary": summary, "keep_from": ctx.base + at })));
    Ok(true)
}

/// Run one turn of chat `id`, whose new user message is already recorded. Every new entry goes to `on` as
/// Event::Record, and the caller stores it (chats::append), so the transcript is current before each step here.
/// `model`: the chat's pick; compaction always uses BRAIN_MODEL.
pub fn run(vault: &Path, id: &str, model: Option<&str>, on: &mut dyn FnMut(Event)) -> Result<String> {
    let mut llm = Llm::from_env()?;
    let backend = Llm { session: format!("brain-chat-{id}-compact"), ..Llm::from_env()? };
    // One session per chat, not per message: OpenCode Go keys its prompt cache on it.
    llm.session = format!("brain-chat-{id}");
    if let Some(m) = model {
        llm.model = m.to_string();
    }
    let limit = nonempty("CHAT_COMPACT_AT").and_then(|v| v.parse().ok()).unwrap_or(COMPACT_AT);
    let mut force = false;
    loop {
        compact(&backend, &chats::load(vault, id)?, limit, force, on)?;
        let ctx = context(&chats::load(vault, id)?);
        let mut messages = ctx.messages;
        match agent::run_with(&llm, vault, &mut messages, ctx.summary.as_deref(), on) {
            Err(e) if !force && overflow(&e.to_string()) => {
                eprintln!("chat {id}: context too long, compacting and retrying: {e}");
                force = true;
            }
            r => return r,
        }
    }
}

/// Name chat `id` from how it started, with BRAIN_MODEL, and store the name. Returns it.
pub fn name(vault: &Path, id: &str) -> Result<String> {
    let llm = Llm { session: format!("brain-chat-{id}-compact"), ..Llm::from_env()? };
    let start: String = as_text(&context(&chats::load(vault, id)?).messages).chars().take(TITLE_START_CHARS).collect();
    let reply = agent::complete(&llm, &format!("Give this chat a short title, at most 6 words, in the language of the chat. Reply with the title only.\n\n{start}"))?;
    let title = clean_title(&reply);
    if title.is_empty() {
        return Err("empty title".into());
    }
    chats::rename(vault, id, &title)?;
    Ok(title)
}

/// First line, without quotes, markdown or a trailing period.
fn clean_title(reply: &str) -> String {
    let line = reply.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let trim = |s: &str| s.trim_matches(|c: char| c.is_whitespace() || "\"'`*#.".contains(c)).to_string();
    let line = trim(line);
    trim(line.strip_prefix("Title:").unwrap_or(&line))
}

/// For AGENT_CMD, which gets one prompt: the last message, prefixed with the recent turns before it.
pub fn flatten(messages: &[Value]) -> String {
    let texts: Vec<&Value> = messages.iter().filter(|m| ["user", "assistant"].contains(&m["role"].as_str().unwrap_or("")) && m["content"].as_str().is_some_and(|c| !c.is_empty())).collect();
    let Some((last, before)) = texts.split_last() else { return String::new() };
    let msg = last["content"].as_str().unwrap_or("");
    let before = &before[before.len().saturating_sub(HISTORY_TURNS)..];
    if before.is_empty() {
        return msg.to_string();
    }
    let mut p = String::from("Recent conversation, for context only:\n");
    for t in before {
        let who = if t["role"] == "assistant" { "Assistant" } else { "User" };
        let text: String = t["content"].as_str().unwrap_or("").chars().take(HISTORY_CHARS).collect();
        p += &format!("{who}: {text}\n");
    }
    p + "\nCurrent message:\n" + msg
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(t: &str) -> Value {
        json!({ "role": "user", "content": t })
    }
    fn bot(t: &str) -> Value {
        json!({ "role": "assistant", "content": t })
    }

    #[test]
    fn context_applies_notices_usage_and_compaction() {
        let entries = [
            user("a"),
            bot("A"),
            json!({ "type": "notice", "text": "⚠ lint" }),
            json!({ "type": "usage", "prompt": 70000, "cached": 0 }),
            user("b"),
        ];
        let c = context(&entries);
        assert_eq!(c.messages[1]["content"], "A\n\n⚠ lint");
        assert_eq!((c.tokens, c.base, c.summary), (70000, 0, None));

        let mut more = entries.to_vec();
        more.push(json!({ "type": "compaction", "summary": "S", "keep_from": 2 }));
        let c = context(&more);
        assert_eq!(c.messages, [user("b")]);
        assert_eq!((c.tokens, c.base, c.summary.as_deref()), (0, 2, Some("S")));
    }

    #[test]
    fn cut_only_at_user_messages() {
        let tool = json!({ "role": "tool", "tool_call_id": "1", "content": "x".repeat(100) }); // ~150 chars as JSON
        let msgs = [user("q1"), bot("a1"), user("q2"), json!({ "role": "assistant", "content": "", "tool_calls": [] }), tool.clone(), tool, bot("a2")];
        // The kept part lands inside turn 2, with no user message after it: nothing to cut (never between call and result).
        assert_eq!(cut(&msgs, 200), None);
        // Everything fits: cut at the first user message after the start (used when the provider refused anyway).
        assert_eq!(cut(&msgs, 1_000_000), Some(2));
        let two_turns = [user("q1"), bot("a1"), user("q2"), bot("a2")];
        assert_eq!(cut(&two_turns, 60), Some(2));
        assert_eq!(cut(&two_turns, 20), None);
    }

    #[test]
    fn overflow_errors() {
        assert!(overflow("LLM error: {\"message\":\"This model's maximum context length is 128000 tokens\"}"));
        assert!(overflow("aiproxy /v1/chat/completions: 400: prompt is too long"));
        assert!(!overflow("aiproxy: 401 unauthorized"));
    }

    #[test]
    fn titles_are_cleaned() {
        assert_eq!(clean_title("\n\"Trip to Kyoto.\"\nextra"), "Trip to Kyoto");
        assert_eq!(clean_title("**Title: Fixing the cache**"), "Fixing the cache");
    }

    #[test]
    fn flatten_for_external_agents() {
        assert_eq!(flatten(&[user("hi")]), "hi");
        let tool = json!({ "role": "tool", "tool_call_id": "1", "content": "x" });
        assert_eq!(flatten(&[user("a"), tool, bot("A"), user("b")]), "Recent conversation, for context only:\nUser: a\nAssistant: A\n\nCurrent message:\nb");
    }
}
