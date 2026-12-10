//! Chat transcripts: `.git/chats/<id>.jsonl`, one entry per line, plus `<id>.json` holding the title.
//! Inside .git/, so never committed and never pushed: chats are scratch, what matters is filed into notes.
//!
//! Entries are OpenAI messages exactly as sent (user, assistant with tool_calls, tool), so each turn resends an
//! unchanged prefix and stays on the provider's prompt cache, plus these, which the model never sees as such:
//!   {"type":"usage","prompt":n,"cached":n}          token use of one LLM round (drives compaction, see turn.rs)
//!   {"type":"notice","text":…}                       server note after a reply (lint, duplicates, errors);
//!                                                    the model sees it appended to that reply
//!   {"type":"aside","user":…,"reply":…}              a `+` capture: shown, never sent to the model
//!   {"type":"compaction","summary":…,"keep_from":n}  messages before index n are replaced by the summary

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{Value, json};

use crate::Result;

const TITLE_CHARS: usize = 60;

fn dir(vault: &Path) -> PathBuf {
    vault.join(".git/chats")
}

/// Chat ids come from the page: letters, digits and `-` only, so they can't name a path outside the chats dir.
pub fn valid(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn file(vault: &Path, id: &str, ext: &str) -> Result<PathBuf> {
    if !valid(id) {
        return Err(format!("bad chat id {id:?}").into());
    }
    Ok(dir(vault).join(format!("{id}.{ext}")))
}

/// All entries of a chat; a chat that doesn't exist yet is empty.
pub fn load(vault: &Path, id: &str) -> Result<Vec<Value>> {
    let text = match fs::read_to_string(file(vault, id, "jsonl")?) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e.into()),
    };
    // A line cut short by a crash is skipped, not fatal.
    Ok(text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
}

/// Append one entry. The first user message also names the chat, until it's renamed.
pub fn append(vault: &Path, id: &str, entry: &Value) -> Result<()> {
    let path = file(vault, id, "jsonl")?;
    fs::create_dir_all(dir(vault))?;
    let mut f = OpenOptions::new().create(true).append(true).open(&path)?;
    writeln!(f, "{entry}")?;
    if entry["role"] == "user" && !file(vault, id, "json")?.exists() {
        let first = entry["content"].as_str().unwrap_or("").lines().next().unwrap_or("");
        write_meta(vault, id, &first.chars().take(TITLE_CHARS).collect::<String>(), true)?;
    }
    Ok(())
}

fn meta(vault: &Path, id: &str) -> Value {
    file(vault, id, "json").ok().and_then(|p| fs::read_to_string(p).ok()).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// `auto`: a stand-in title (the first line), to be replaced by a proper one after the first reply (turn::name).
fn write_meta(vault: &Path, id: &str, title: &str, auto: bool) -> Result<()> {
    fs::create_dir_all(dir(vault))?;
    let mut m = json!({ "title": title.trim().chars().take(TITLE_CHARS).collect::<String>() });
    if auto {
        m["auto"] = true.into();
    }
    fs::write(file(vault, id, "json")?, m.to_string())?;
    Ok(())
}

/// The chat still has its stand-in title: not named by the model or renamed by the owner yet.
pub fn needs_title(vault: &Path, id: &str) -> bool {
    meta(vault, id)["auto"] == true
}

pub fn title(vault: &Path, id: &str) -> String {
    meta(vault, id)["title"].as_str().unwrap_or("").to_string()
}

pub fn rename(vault: &Path, id: &str, title: &str) -> Result<()> {
    write_meta(vault, id, title, false)
}

pub fn delete(vault: &Path, id: &str) -> Result<()> {
    for ext in ["jsonl", "json"] {
        match fs::remove_file(file(vault, id, ext)?) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

/// Deletes chats not used for `days` days; returns how many.
pub fn prune(vault: &Path, days: u64, now: u64) -> usize {
    let old = list(vault).into_iter().filter(|c| c["updated"].as_u64().is_some_and(|u| u + days * 86_400 < now));
    old.filter(|c| c["id"].as_str().is_some_and(|id| delete(vault, id).is_ok())).count()
}

/// Every chat as {id, title, updated (unix seconds)}, most recently used first.
pub fn list(vault: &Path) -> Vec<Value> {
    let mut chats: Vec<(u64, Value)> = fs::read_dir(dir(vault))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".jsonl")?;
            let updated = e.metadata().ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs();
            Some((updated, json!({ "id": id, "title": title(vault, id), "updated": updated })))
        })
        .collect();
    chats.sort_unstable_by_key(|c| std::cmp::Reverse(c.0));
    chats.into_iter().map(|(_, c)| c).collect()
}

/// The chat as the page draws it, in order: {kind: user|text|step|notice, text}. Same kinds as the live stream.
pub fn display(entries: &[Value]) -> Vec<Value> {
    let item = |kind: &str, text: &str| json!({ "kind": kind, "text": text });
    let mut items = vec![];
    for e in entries {
        match (e["role"].as_str(), e["type"].as_str()) {
            (Some("user"), _) => items.push(item("user", e["content"].as_str().unwrap_or(""))),
            (Some("assistant"), _) => {
                if let Some(t) = e["content"].as_str().map(str::trim).filter(|t| !t.is_empty()) {
                    items.push(item("text", t));
                }
                for c in e["tool_calls"].as_array().into_iter().flatten() {
                    let name = c["function"]["name"].as_str().unwrap_or("");
                    let args: Value = serde_json::from_str(c["function"]["arguments"].as_str().unwrap_or("{}")).unwrap_or_default();
                    // A batch shows its steps, as it did live.
                    match (name, args["calls"].as_array()) {
                        ("batch", Some(calls)) => {
                            items.extend(calls.iter().map(|c| item("step", &crate::agent::summary(c["tool"].as_str().unwrap_or(""), &c["args"]))))
                        }
                        _ => items.push(item("step", &crate::agent::summary(name, &args))),
                    }
                }
            }
            (_, Some("notice")) => items.push(item("notice", e["text"].as_str().unwrap_or(""))),
            (_, Some("aside")) => {
                items.push(item("user", e["user"].as_str().unwrap_or("")));
                items.push(item("text", e["reply"].as_str().unwrap_or("")));
            }
            (_, Some("compaction")) => items.push(item("step", "Summarized earlier conversation")),
            _ => {}
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_cant_leave_the_dir() {
        assert!(valid("mabc123-x9"));
        for bad in ["", "../x", "a/b", "a.b", &"x".repeat(65)] {
            assert!(!valid(bad), "{bad}");
        }
    }

    #[test]
    fn store_list_rename_delete() {
        let vault = std::env::temp_dir().join(format!("brain-chats-test-{}", std::process::id()));
        append(&vault, "c1", &json!({ "role": "user", "content": "first line\nsecond" })).unwrap();
        append(&vault, "c1", &json!({ "role": "user", "content": "later" })).unwrap();
        assert_eq!(load(&vault, "c1").unwrap().len(), 2);
        assert_eq!(title(&vault, "c1"), "first line");
        assert!(needs_title(&vault, "c1"));
        rename(&vault, "c1", " Trip ").unwrap();
        assert_eq!(list(&vault), [json!({ "id": "c1", "title": "Trip", "updated": list(&vault)[0]["updated"] })]);
        assert!(!needs_title(&vault, "c1"));
        let now = list(&vault)[0]["updated"].as_u64().unwrap();
        assert_eq!(prune(&vault, 1, now), 0);
        assert_eq!(prune(&vault, 1, now + 2 * 86_400), 1);
        assert!(list(&vault).is_empty());
        append(&vault, "c1", &json!({ "role": "user", "content": "again" })).unwrap();
        delete(&vault, "c1").unwrap();
        assert!(list(&vault).is_empty() && load(&vault, "c1").unwrap().is_empty());
        assert!(append(&vault, "../x", &json!({})).is_err());
        fs::remove_dir_all(&vault).unwrap();
    }

    #[test]
    fn display_in_order() {
        let call = |name: &str, args: Value| json!({ "id": "1", "type": "function", "function": { "name": name, "arguments": args.to_string() } });
        let entries = [
            json!({ "role": "user", "content": "hi" }),
            json!({ "role": "assistant", "content": "Checking.", "tool_calls": [
                call("read", json!({ "path": "me/work.md" })),
                call("batch", json!({ "calls": [{ "tool": "run", "args": { "argv": ["git", "log"] } }] })),
            ] }),
            json!({ "role": "tool", "tool_call_id": "1", "content": "…" }),
            json!({ "type": "usage", "prompt": 10, "cached": 0 }),
            json!({ "role": "assistant", "content": "Done." }),
            json!({ "type": "notice", "text": "⚠ 1 problem left" }),
            json!({ "type": "compaction", "summary": "s", "keep_from": 1 }),
            json!({ "type": "aside", "user": "+ milk", "reply": "Saved" }),
        ];
        let kinds: Vec<String> = display(&entries).iter().map(|i| format!("{} {}", i["kind"].as_str().unwrap(), i["text"].as_str().unwrap())).collect();
        assert_eq!(
            kinds,
            [
                "user hi",
                "text Checking.",
                "step Read me/work.md",
                "step Run git log",
                "text Done.",
                "notice ⚠ 1 problem left",
                "step Summarized earlier conversation",
                "user + milk",
                "text Saved"
            ]
        );
    }
}
