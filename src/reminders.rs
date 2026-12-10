//! Reminders: the agent sets them (tools `remind` and `reminders`), `brain serve` sends each one as a Web Push
//! (push.rs) when it's due. Pending ones live in `.git/reminders.json`; a sent one is gone.
//! Times are the server's local time: run it with TZ set to where the owner lives.

use std::fs::{self, File};
use std::path::Path;
use std::thread;
use std::time::Duration;

use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use serde_json::{Value, json};

use crate::{Result, chats, push};

/// How often `watch` looks for due reminders: they go out at most this late.
const TICK: Duration = Duration::from_secs(30);
const SHOWN: &str = "%a %-d %b %H:%M";

/// Load, change and save the list under a file lock: the agent can run in `brain ask` too, another process.
fn with<T>(vault: &Path, f: impl FnOnce(&mut Vec<Value>) -> Result<T>) -> Result<T> {
    let lock = File::create(vault.join(".git/reminders.lock"))?;
    lock.lock()?;
    let path = vault.join(".git/reminders.json");
    let mut list: Vec<Value> = fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let before = list.clone();
    let out = f(&mut list)?;
    if list != before {
        fs::write(&path, Value::from(list).to_string())?;
    }
    Ok(out)
}

fn at(r: &Value) -> Option<DateTime<Local>> {
    DateTime::parse_from_rfc3339(r["at"].as_str()?).ok().map(|t| t.with_timezone(&Local))
}

/// "in 3 d 14 h", "in 2 h 5 min", "in 4 min": lets the model see if it got the time it meant.
fn until(d: chrono::Duration) -> String {
    let (days, hours, mins) = (d.num_days(), d.num_hours() % 24, (d.num_minutes() % 60).max(1));
    match (days, hours) {
        (0, 0) => format!("in {mins} min"),
        (0, h) => format!("in {h} h {mins} min"),
        (d, h) => format!("in {d} d {h} h"),
    }
}

/// Tool `remind`: `when` is local "YYYY-MM-DD HH:MM"; `chat` is the chat it was set in, if any.
pub fn add(vault: &Path, when: &str, text: &str, chat: Option<&str>, now: DateTime<Local>) -> Result<String> {
    let naive = NaiveDateTime::parse_from_str(when.trim(), "%Y-%m-%d %H:%M").map_err(|_| format!("`at` must be \"YYYY-MM-DD HH:MM\", got {when:?}"))?;
    let t = Local.from_local_datetime(&naive).earliest().ok_or("that time doesn't exist here (clock change)")?;
    if t <= now {
        return Err(format!("{} has passed; it's now {}", t.format(SHOWN), now.format(SHOWN)).into());
    }
    if text.trim().is_empty() {
        return Err("missing reminder text".into());
    }
    // Short ids for the model to cancel by; one is reused only after the reminder holding it is gone.
    let id = with(vault, |list| {
        let n = list.iter().filter_map(|r| r["id"].as_str()?.strip_prefix('r')?.parse::<u32>().ok()).max().unwrap_or(0) + 1;
        list.push(json!({ "id": format!("r{n}"), "at": t.to_rfc3339(), "text": text.trim(), "chat": chat }));
        Ok(format!("r{n}"))
    })?;
    Ok(format!("Reminder {id} set for {} ({}): {}", t.format(SHOWN), until(t - now), text.trim()))
}

/// Tool `reminders`: the pending ones, after cancelling `cancel` if given.
pub fn list(vault: &Path, cancel: Option<&str>) -> Result<String> {
    with(vault, |list| {
        let mut out = String::new();
        if let Some(id) = cancel {
            let n = list.len();
            list.retain(|r| r["id"] != id);
            if list.len() == n {
                return Err(format!("no pending reminder {id}").into());
            }
            out += &format!("Cancelled {id}.\n");
        }
        list.sort_by_key(at);
        for r in list.iter() {
            out += &format!("{} {}: {}\n", r["id"].as_str().unwrap_or(""), at(r).map(|t| t.format(SHOWN).to_string()).unwrap_or_default(), r["text"].as_str().unwrap_or(""));
        }
        if list.is_empty() {
            out += "No pending reminders.";
        }
        Ok(out.trim_end().to_string())
    })
}

/// Send what's due. One stays pending until at least one device got it, so a reminder set before the phone
/// subscribed, or due while the network was down, still arrives (late).
fn tick(vault: &Path) -> Result<()> {
    with(vault, |list| {
        let now = Local::now();
        let mut result = Ok(());
        list.retain(|r| {
            if at(r).is_none_or(|t| t > now) {
                return true;
            }
            match push::send_all(vault, &json!({ "title": "Reminder", "body": r["text"], "chat": r["chat"] })) {
                Ok(0) => true,
                Ok(_) => {
                    eprintln!("reminder {} sent", r["id"].as_str().unwrap_or(""));
                    note(vault, r);
                    false
                }
                Err(e) => {
                    result = Err(e);
                    true
                }
            }
        });
        result
    })
}

/// The sent reminder also goes into the chat it was set in (unless that chat is gone), so a reply there can
/// act on it ("done", "snooze 1 h"): the model sees it after its last reply.
fn note(vault: &Path, r: &Value) {
    let Some(id) = r["chat"].as_str() else { return };
    if chats::load(vault, id).is_ok_and(|e| !e.is_empty()) {
        let text = format!("⏰ Reminder: {}", r["text"].as_str().unwrap_or(""));
        if let Err(e) = chats::append(vault, id, &json!({ "type": "notice", "text": text })) {
            eprintln!("reminder: chat {id}: {e}");
        }
    }
}

/// `brain serve`: forever, send reminders when due.
pub fn watch(vault: &Path) {
    loop {
        if let Err(e) = tick(vault) {
            eprintln!("reminders: {e}");
        }
        thread::sleep(TICK);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_list_cancel() {
        let vault = std::env::temp_dir().join(format!("brain-reminders-test-{}", std::process::id()));
        fs::create_dir_all(vault.join(".git")).unwrap();
        let now = Local.with_ymd_and_hms(2026, 12, 8, 18, 30, 0).unwrap();
        assert!(add(&vault, "2026-12-08 18:00", "late", None, now).unwrap_err().to_string().contains("has passed"));
        assert!(add(&vault, "tomorrow", "x", None, now).is_err());
        let r = add(&vault, "2026-12-11 09:00", "Call the dentist", None, now).unwrap();
        assert!(r.ends_with("set for Fri 11 Dec 09:00 (in 2 d 14 h): Call the dentist"), "{r}");
        assert!(add(&vault, "2026-12-08 20:05", "Stretch", None, now).unwrap().contains("(in 1 h 35 min)"));
        let l = list(&vault, None).unwrap();
        assert!(l.find("Stretch").unwrap() < l.find("dentist").unwrap(), "soonest first: {l}");
        let id = l.split(' ').next().unwrap().to_string();
        assert_eq!(list(&vault, Some(&id)).unwrap().lines().count(), 2);
        assert!(list(&vault, Some(&id)).is_err());
        fs::remove_dir_all(&vault).unwrap();
    }

    #[test]
    fn noted_in_its_chat_unless_gone() {
        let vault = std::env::temp_dir().join(format!("brain-reminders-note-{}", std::process::id()));
        chats::append(&vault, "c1", &json!({ "role": "user", "content": "hi" })).unwrap();
        note(&vault, &json!({ "text": "Stretch", "chat": "c1" }));
        note(&vault, &json!({ "text": "Stretch", "chat": "gone" }));
        note(&vault, &json!({ "text": "Stretch", "chat": null }));
        assert_eq!(chats::load(&vault, "c1").unwrap()[1], json!({ "type": "notice", "text": "⏰ Reminder: Stretch" }));
        assert!(chats::load(&vault, "gone").unwrap().is_empty());
        fs::remove_dir_all(&vault).unwrap();
    }
}
