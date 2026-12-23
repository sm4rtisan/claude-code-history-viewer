//! `OpenHands` provider (classic `All-Hands-AI` 0.x local session store).
//!
//! Reads `~/.openhands/sessions/<sid>/events/<N>.json` (N = integer event id,
//! 0-based) plus `metadata.json`. Each event JSON is `event_to_dict()`:
//! - top-level `action` (an `ActionType` string) OR `observation` (an
//!   `ObservationType` string) is the discriminator;
//! - `source` is `"user" | "agent" | "environment"`;
//! - a chat turn is `action == "message"` (`source` "user"/"agent"); a tool call
//!   is any other `action` (run/read/write/…); a tool result is an
//!   `observation`, linked to its call via `cause` (= the action's `id`).
//!
//! Displayable text: `args.content` for messages, top-level `content` for
//! observations, `args.{command,code,path,thought}` for tool calls. We map these
//! to the viewer's Claude-style blocks. All sessions surface under one synthetic
//! "`OpenHands`" project (the store has no project/cwd grouping).
//!
//! Scope: this targets classic `OpenHands` 0.x (`openhands/events`); the newer V1
//! `software-agent-sdk` uses a different, cwd-relative layout and is not covered.

use crate::commands::session::SearchFilters;
use crate::commands::stats::session_files::{read_history_bytes, FileVersion, RecordFolder};
use crate::models::{ClaudeMessage, ClaudeProject, ClaudeSession};
use crate::providers::ProviderInfo;
use crate::utils::build_provider_message;
use chrono::{DateTime, Utc};
use rayon::prelude::*;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const PROVIDER: &str = "openhands";
const SCHEME: &str = "openhands://";
const PROJECT_KEY: &str = "__workspace__";
const SUMMARY_MAX_CHARS: usize = 80;

/// `~/.openhands/sessions` (the classic `file_store_path` default).
fn sessions_dir() -> Option<PathBuf> {
    let dir = crate::utils::home_dir()?
        .join(".openhands")
        .join("sessions");
    if dir.is_dir() {
        Some(dir)
    } else {
        None
    }
}

/// Detect an `OpenHands` installation.
pub fn detect() -> Option<ProviderInfo> {
    let dir = sessions_dir()?;
    Some(ProviderInfo {
        id: PROVIDER.to_string(),
        display_name: "OpenHands".to_string(),
        is_available: !session_ids(&dir).is_empty(),
        base_path: dir.to_string_lossy().to_string(),
    })
}

/// Base path (`~/.openhands/sessions`), for the file watcher.
pub fn get_base_path() -> Option<String> {
    sessions_dir().map(|p| p.to_string_lossy().to_string())
}

/// Conversation ids = immediate subdirectories of `sessions/` that have an
/// `events/` dir.
fn session_ids(sessions: &Path) -> Vec<String> {
    WalkDir::new(sessions)
        .min_depth(1)
        .max_depth(1)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| !e.path_is_symlink())
        .filter(|e| e.file_type().is_dir())
        .filter(|e| e.path().join("events").is_dir())
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .collect()
}

/// Identity of the single synthetic project — shared by scan and search so
/// search hits group under the scanned project (#672).
fn project_path() -> String {
    format!("{SCHEME}{PROJECT_KEY}")
}

/// One synthetic project holding every `OpenHands` conversation.
pub fn scan_projects() -> Result<Vec<ClaudeProject>, String> {
    let Some(dir) = sessions_dir() else {
        return Ok(vec![]);
    };
    let ids = session_ids(&dir);
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let mut message_count = 0usize;
    let mut last_modified = String::new();
    for sid in &ids {
        let events = dir.join(sid).join("events");
        message_count += event_files(&events).len();
        let mtime = dir_mtime_rfc3339(&dir.join(sid));
        if mtime > last_modified {
            last_modified = mtime;
        }
    }
    Ok(vec![ClaudeProject {
        name: "OpenHands".to_string(),
        path: project_path(),
        actual_path: "OpenHands".to_string(),
        session_count: ids.len(),
        message_count,
        last_modified,
        git_info: None,
        provider: Some(PROVIDER.to_string()),
        storage_type: Some("json".to_string()),
        custom_directory_label: None,
    }])
}

/// Load the conversations (sessions) of the synthetic `OpenHands` project.
pub fn load_sessions(
    _project_path: &str,
    _exclude_sidechain: bool,
) -> Result<Vec<ClaudeSession>, String> {
    let Some(dir) = sessions_dir() else {
        return Ok(vec![]);
    };
    let mut sessions = Vec::new();
    for sid in session_ids(&dir) {
        let session_dir = dir.join(&sid);
        let events = session_dir.join("events");
        let files = event_files(&events);
        if files.is_empty() {
            continue;
        }
        // Fingerprint the files themselves: old events can be edited without
        // changing the directory or its newest timestamp.
        let (summary, first_ts, last_ts, has_tool_use) = listed_overview(&events, &files);
        let title = read_metadata_title(&session_dir);
        let mtime = dir_mtime_rfc3339(&session_dir);
        let first = first_ts.unwrap_or_else(|| mtime.clone());
        let last = last_ts.unwrap_or(mtime);
        sessions.push(ClaudeSession {
            session_id: format!("{SCHEME}{sid}"),
            actual_session_id: sid.clone(),
            file_path: format!("{SCHEME}{sid}"),
            project_name: "OpenHands".to_string(),
            message_count: files.len(),
            first_message_time: first,
            last_message_time: last.clone(),
            last_modified: last,
            has_tool_use,
            has_errors: false,
            summary: title
                .filter(|t| !t.trim().is_empty())
                .or(summary)
                .or_else(|| Some(sid.clone())),
            is_renamed: false,
            provider: Some(PROVIDER.to_string()),
            storage_type: Some("json".to_string()),
            entrypoint: None,
        });
    }
    sessions.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
    Ok(sessions)
}

pub(super) fn event_directory(session_path: &str) -> Option<PathBuf> {
    events_dir_for(session_path.strip_prefix(SCHEME).unwrap_or(session_path)).ok()
}

pub(super) fn message_source(session_path: &str) -> Option<super::message_source::Version> {
    use super::message_source::{Layout, Version};
    let events = event_directory(session_path)?;
    let directory = FileVersion::directory(&events);
    let (files, complete) = listed_event_files(&events);
    if !complete {
        return None;
    }
    match directory {
        Some(stamp) => Version::tree(files, Layout::OpenHands, vec![(events, stamp)]),
        None => Version::files(files),
    }
}

/// Load the events of one local conversation.
pub fn load_messages(session_path: &str) -> Result<Vec<ClaudeMessage>, String> {
    let sid = session_path.strip_prefix(SCHEME).unwrap_or(session_path);
    let events = events_dir_for(sid)?;
    let files = event_files(&events);
    Ok(read_events(
        session_path,
        &events,
        files.par_iter().map(|p| (p.as_path(), None)),
    )
    .0)
}

// Each event opens a different file in the same directory. Limit parallel
// work per directory so large sessions don't contend on a single folder.
const EVENT_READERS: usize = 4;

pub(super) fn read_events<'a>(
    session_path: &str,
    events: &Path,
    files: impl IndexedParallelIterator<Item = (&'a Path, Option<FileVersion>)>,
) -> (Vec<ClaudeMessage>, bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let Ok(folder) = RecordFolder::open(events) else {
        return (Vec::new(), false);
    };
    let complete = AtomicBool::new(true);
    let sid = session_path.strip_prefix(SCHEME).unwrap_or(session_path);
    // Enumerate before filtering so a damaged record cannot change
    // fallback ids. A failed read must not publish a partial transcript.
    let min_len = (files.len() / EVENT_READERS).max(32);
    let rows = files
        .with_min_len(min_len)
        .enumerate()
        .filter_map(|(idx, (path, stamp))| {
            let data = folder
                .read_versioned(path, stamp)
                .inspect_err(|_| complete.store(false, Ordering::Relaxed))
                .ok()?;
            let event = serde_json::from_slice(&data).ok()?;
            convert_event(&event, sid, idx)
        })
        .collect();
    (rows, complete.into_inner())
}

/// Search across all `OpenHands` conversations.
pub fn search(query: &str, limit: usize) -> Result<Vec<ClaudeMessage>, String> {
    Ok(search_with_filters(
        query,
        limit,
        &SearchFilters::unrestricted(),
    ))
}

pub(crate) fn search_with_filters(
    query: &str,
    limit: usize,
    filters: &SearchFilters<'_>,
) -> Vec<ClaudeMessage> {
    let Some(dir) = sessions_dir() else {
        return vec![];
    };
    let project_path = project_path();
    if limit == 0 || !filters.matches_project(Some(&project_path), Some("OpenHands")) {
        return vec![];
    }
    let query_lower = query.to_lowercase();
    let mut results = Vec::new();
    for sid in session_ids(&dir) {
        if !filters.matches_session(&sid) {
            continue;
        }
        let events = dir.join(&sid).join("events");
        let Ok(folder) = RecordFolder::open(&events) else {
            continue;
        };
        // Bound speculative reads and retained hits. The original numeric
        // order and index (including any unreadable files) determine ids.
        const BATCH: usize = 256;
        for (batch, files) in event_files(&events).chunks(BATCH).enumerate() {
            let hits: Vec<_> = files
                .par_iter()
                .with_min_len((files.len() / EVENT_READERS).max(16))
                .enumerate()
                .filter_map(|(i, path)| {
                    let data = folder.read(path).ok()?;
                    let event = serde_json::from_slice::<Value>(&data).ok()?;
                    let msg = convert_event(&event, &sid, batch * BATCH + i)?;
                    (filters.matches_message(&msg)
                        && msg.content.as_ref().is_some_and(|c| {
                            super::result_evidence::content_matches(c, &query_lower)
                        }))
                    .then_some(msg)
                })
                .collect();
            for mut msg in hits.into_iter().take(limit - results.len()) {
                msg.project_name = Some("OpenHands".to_string());
                msg.project_path = Some(project_path.clone());
                results.push(msg);
            }
            if results.len() == limit {
                return results;
            }
        }
    }
    results
}

// ============================================================================
// Event handling
// ============================================================================

/// `events/<N>.json` files sorted by their integer id.
fn event_files(events: &Path) -> Vec<PathBuf> {
    listed_event_files(events).0
}

fn listed_event_files(events: &Path) -> (Vec<PathBuf>, bool) {
    let mut complete = true;
    let mut files: Vec<(i64, PathBuf)> = WalkDir::new(events)
        .min_depth(1)
        .max_depth(1)
        .into_iter()
        .filter_map(|entry| entry.inspect_err(|_| complete = false).ok())
        .filter(|e| !e.path_is_symlink())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) != Some("json") {
                return None;
            }
            let n: i64 = p.file_stem().and_then(|s| s.to_str())?.parse().ok()?;
            Some((n, p.to_path_buf()))
        })
        .collect();
    files.sort_by_key(|(n, _)| *n);
    (files.into_iter().map(|(_, p)| p).collect(), complete)
}

fn events_dir_for(sid: &str) -> Result<PathBuf, String> {
    // sid must be a single safe path component (no traversal).
    if sid.is_empty() || sid.contains('/') || sid.contains('\\') || sid.contains("..") {
        return Err(format!("Invalid OpenHands session id: {sid}"));
    }
    let dir = sessions_dir().ok_or("OpenHands sessions path not found")?;
    let events = dir.join(sid).join("events");
    if events.is_dir() {
        Ok(events)
    } else {
        Err(format!("OpenHands session not found: {sid}"))
    }
}

/// Convert one classic-`OpenHands` event dict to a `ClaudeMessage`.
fn convert_event(event: &Value, sid: &str, idx: usize) -> Option<ClaudeMessage> {
    let source = event.get("source").and_then(Value::as_str).unwrap_or("");
    let timestamp = event
        .get("timestamp")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let event_id = event
        .get("id")
        .map(ToString::to_string)
        .unwrap_or_else(|| idx.to_string());
    let uuid = format!("{sid}-{event_id}");

    if let Some(action) = event.get("action").and_then(Value::as_str) {
        match action {
            "system" | "null" | "change_agent_state" => None,
            "message" => {
                let text = event
                    .get("args")
                    .and_then(|a| a.get("content"))
                    .and_then(Value::as_str)
                    .or_else(|| event.get("message").and_then(Value::as_str))
                    .unwrap_or("");
                if text.is_empty() {
                    return None;
                }
                let role = if source == "user" {
                    "user"
                } else {
                    "assistant"
                };
                Some(make_msg(
                    PROVIDER,
                    uuid,
                    sid,
                    timestamp,
                    role,
                    vec![json!({ "type": "text", "text": text })],
                ))
            }
            // Any other action is an agent tool call.
            _ => {
                let mut blocks = Vec::new();
                if let Some(thought) = event
                    .get("args")
                    .and_then(|a| a.get("thought"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    blocks.push(json!({ "type": "text", "text": thought }));
                }
                let input = event.get("args").cloned().unwrap_or_else(|| json!({}));
                blocks.push(json!({
                    "type": "tool_use",
                    "id": event_id,
                    "name": action,
                    "input": input
                }));
                Some(make_msg(
                    PROVIDER,
                    uuid,
                    sid,
                    timestamp,
                    "assistant",
                    blocks,
                ))
            }
        }
    } else if let Some(_obs) = event.get("observation").and_then(Value::as_str) {
        let content = event
            .get("content")
            .map(|c| match c {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        let tool_use_id = event
            .get("cause")
            .map(ToString::to_string)
            .unwrap_or_default();
        let is_error = event.get("observation").and_then(Value::as_str) == Some("error");
        let mut result = json!({
            "type":"tool_result", "tool_use_id":tool_use_id,
            "content":content, "is_error":is_error, "is_error_source":"derived"
        });
        if let Some(extras) = event.get("extras") {
            super::result_evidence::attach(&mut result, extras, &uuid, sid, 0);
        }
        Some(make_msg(
            PROVIDER,
            uuid,
            sid,
            timestamp,
            "user",
            vec![result],
        ))
    } else {
        None
    }
}

fn make_msg(
    provider: &str,
    uuid: String,
    sid: &str,
    timestamp: String,
    role: &str,
    blocks: Vec<Value>,
) -> ClaudeMessage {
    build_provider_message(
        provider,
        uuid,
        sid,
        timestamp,
        role,
        Some(role),
        Some(Value::Array(blocks)),
        None,
    )
}

type Overview = (Option<String>, Option<String>, Option<String>, bool);

fn listed_overview(events: &Path, files: &[PathBuf]) -> Overview {
    let complete = std::sync::atomic::AtomicBool::new(true);
    super::summary_cache::read(
        PROVIDER,
        events,
        || {
            if !complete.load(std::sync::atomic::Ordering::Relaxed) {
                return None;
            }
            super::message_source::Version::files(files.to_vec())
        },
        || {
            // Ordered chunks preserve the earliest user prompt and timestamps
            // even when later events finish reading first.
            let folder = RecordFolder::open(events).ok()?;
            let mut result = Overview::default();
            let parts: Vec<_> = files
                .par_chunks(files.len().div_ceil(EVENT_READERS).max(64))
                .map(|chunk| session_overview(&folder, chunk, &complete))
                .collect();
            for (summary, first, last, tool_use) in parts {
                result.0 = result.0.or(summary);
                result.1 = result.1.or(first);
                result.2 = last.or(result.2);
                result.3 |= tool_use;
            }
            Some(result)
        },
    )
    .unwrap_or_default()
}

fn session_overview(
    folder: &RecordFolder<'_>,
    files: &[PathBuf],
    complete: &std::sync::atomic::AtomicBool,
) -> Overview {
    let mut summary = None;
    let mut first_ts = None;
    let mut last_ts = None;
    let mut has_tool_use = false;
    for path in files {
        let Ok(data) = folder.read(path) else {
            complete.store(false, std::sync::atomic::Ordering::Relaxed);
            continue;
        };
        let Ok(event) = serde_json::from_slice::<Value>(&data) else {
            continue;
        };
        if let Some(ts) = event.get("timestamp").and_then(Value::as_str) {
            if first_ts.is_none() {
                first_ts = Some(ts.to_string());
            }
            last_ts = Some(ts.to_string());
        }
        let action = event.get("action").and_then(Value::as_str);
        if matches!(action, Some(a) if !matches!(a, "message" | "system" | "null" | "change_agent_state"))
            || event.get("observation").is_some()
        {
            has_tool_use = true;
        }
        if summary.is_none()
            && action == Some("message")
            && event.get("source").and_then(Value::as_str) == Some("user")
        {
            summary = event
                .get("args")
                .and_then(|a| a.get("content"))
                .and_then(Value::as_str)
                .map(summarize);
        }
    }
    (summary, first_ts, last_ts, has_tool_use)
}

fn read_metadata_title(session_dir: &Path) -> Option<String> {
    let data = read_history_bytes(&session_dir.join("metadata.json")).ok()?;
    let meta: Value = serde_json::from_slice(&data).ok()?;
    meta.get("title")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn summarize(text: &str) -> String {
    let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().count() > SUMMARY_MAX_CHARS {
        format!(
            "{}…",
            cleaned.chars().take(SUMMARY_MAX_CHARS).collect::<String>()
        )
    } else {
        cleaned
    }
}

fn dir_mtime_rfc3339(path: &Path) -> String {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
        .map(|d| {
            #[allow(clippy::cast_possible_wrap)]
            DateTime::from_timestamp(d.as_secs() as i64, 0)
                .unwrap_or_else(Utc::now)
                .to_rfc3339()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_event() -> Value {
        json!({ "id": 1, "timestamp": "2026-06-20T10:00:00", "source": "user",
            "message": "run ls", "action": "message",
            "args": { "content": "run ls" } })
    }
    fn assistant_event() -> Value {
        json!({ "id": 7, "timestamp": "2026-06-20T10:00:05", "source": "agent",
            "message": "Sure", "action": "message", "args": { "content": "Sure, listing." } })
    }
    fn toolcall_event() -> Value {
        json!({ "id": 8, "timestamp": "2026-06-20T10:00:06", "source": "agent",
            "message": "Running command: ls -la", "action": "run",
            "args": { "command": "ls -la", "thought": "let me list" } })
    }
    fn observation_event() -> Value {
        json!({ "id": 9, "timestamp": "2026-06-20T10:00:07", "source": "agent",
            "cause": 8, "observation": "run", "content": "total 8\nfile.rs",
            "extras": { "metadata": { "exit_code": 0 } } })
    }
    fn system_event() -> Value {
        json!({ "id": 0, "source": "agent", "action": "system", "args": { "content": "sys prompt" } })
    }

    #[test]
    fn convert_user_and_assistant_messages() {
        let u = convert_event(&user_event(), "s1", 0).unwrap();
        assert_eq!(u.role.as_deref(), Some("user"));
        assert_eq!(u.uuid, "s1-1");
        assert_eq!(u.provider.as_deref(), Some("openhands"));
        assert_eq!(u.content.as_ref().unwrap()[0]["text"], "run ls");

        let a = convert_event(&assistant_event(), "s1", 1).unwrap();
        assert_eq!(a.role.as_deref(), Some("assistant"));
        assert_eq!(a.content.as_ref().unwrap()[0]["text"], "Sure, listing.");
    }

    #[test]
    fn convert_tool_call_and_observation_link_by_cause() {
        let call = convert_event(&toolcall_event(), "s1", 2).unwrap();
        assert_eq!(call.role.as_deref(), Some("assistant"));
        let cb = call.content.as_ref().unwrap().as_array().unwrap();
        assert_eq!(cb[0]["type"], "text"); // thought
        assert_eq!(cb[1]["type"], "tool_use");
        assert_eq!(cb[1]["id"], "8");
        assert_eq!(cb[1]["name"], "run");
        assert_eq!(cb[1]["input"]["command"], "ls -la");

        let obs = convert_event(&observation_event(), "s1", 3).unwrap();
        assert_eq!(obs.role.as_deref(), Some("user"));
        let ob = obs.content.as_ref().unwrap().as_array().unwrap();
        assert_eq!(ob[0]["type"], "tool_result");
        assert_eq!(ob[0]["tool_use_id"], "8"); // == toolcall id (cause)
        assert!(ob[0]["content"].as_str().unwrap().contains("file.rs"));
    }

    #[test]
    fn system_and_unknown_records_are_skipped() {
        assert!(convert_event(&system_event(), "s1", 0).is_none());
        assert!(convert_event(&json!({ "id": 1, "source": "agent" }), "s1", 0).is_none());
    }

    #[test]
    #[serial_test::serial]
    fn transcript_preserves_numeric_order_and_fallback_ids_across_bad_events() {
        let home = crate::test_utils::SandboxHome::new();
        let events = home.path().join(".openhands/sessions/s1/events");
        fs::create_dir_all(&events).unwrap();
        let damaged = [4, 64, 192];
        for i in (0..259).rev() {
            let mut event = user_event();
            event.as_object_mut().unwrap().remove("id");
            event["args"]["content"] = json!(format!("line {i}"));
            let data = if damaged.contains(&i) {
                "{".to_string()
            } else {
                event.to_string()
            };
            fs::write(events.join(format!("{i}.json")), data).unwrap();
        }
        let msgs = load_messages("openhands://s1").unwrap();
        assert_eq!(msgs.len(), 256);
        let intact = (0..259).filter(|i| !damaged.contains(i));
        for (msg, i) in msgs.iter().zip(intact) {
            assert_eq!(msg.uuid, format!("s1-{i}"));
            assert_eq!(
                msg.content.as_ref().unwrap()[0]["text"],
                format!("line {i}")
            );
        }
    }

    #[test]
    fn an_event_removed_after_enumeration_does_not_cache_a_partial_view() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("1.json");
        fs::write(&first, user_event().to_string()).unwrap();
        fs::write(dir.path().join("2.json"), assistant_event().to_string()).unwrap();
        let files = event_files(dir.path());
        fs::remove_file(first).unwrap();
        let (rows, complete) = read_events(
            "openhands://s1",
            dir.path(),
            files.par_iter().map(|p| (p.as_path(), None)),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].uuid, "s1-7");
        assert!(!complete);
    }

    #[test]
    fn overview_keeps_file_order_and_rechecks_old_events() {
        let events = tempfile::tempdir().unwrap();
        for id in 0..259 {
            let mut record = if id == 65 {
                toolcall_event()
            } else {
                user_event()
            };
            record["timestamp"] = json!(id.to_string());
            record["args"]["content"] = json!(format!("message {id}"));
            fs::write(events.path().join(format!("{id}.json")), record.to_string()).unwrap();
        }
        let files = event_files(events.path());
        let overview = || listed_overview(events.path(), &files);
        assert_eq!(
            overview(),
            (
                Some("message 0".into()),
                Some("0".into()),
                Some("258".into()),
                true
            )
        );
        assert_eq!(overview().0.as_deref(), Some("message 0"));
        fs::write(&files[0], "invalid").unwrap();
        fs::write(&files[65], "invalid").unwrap();
        assert_eq!(
            overview(),
            (
                Some("message 1".into()),
                Some("1".into()),
                Some("258".into()),
                false
            )
        );
    }

    #[test]
    #[serial_test::serial]
    fn old_event_edits_and_new_event_files_invalidate_the_window() {
        let home = crate::test_utils::SandboxHome::new();
        let events = home.path().join(".openhands/sessions/s1/events");
        fs::create_dir_all(&events).unwrap();
        let first = events.join("1.json");
        fs::write(&first, user_event().to_string()).unwrap();
        let load = || {
            crate::commands::multi_provider::window::messages("openhands", "openhands://s1", 0)
                .unwrap()
                .messages
        };
        let a = load();
        assert!(std::sync::Arc::ptr_eq(&a, &load()));
        fs::write(&first, assistant_event().to_string()).unwrap();
        assert_eq!(load()[0].uuid, "s1-7");
        fs::write(events.join("9.json"), user_event().to_string()).unwrap();
        assert_eq!(load().len(), 2);
        fs::remove_file(&first).unwrap();
        assert_eq!(load()[0].uuid, "s1-1");
    }

    #[test]
    fn events_dir_rejects_traversal() {
        assert!(events_dir_for("../../etc").is_err());
        assert!(events_dir_for("a/b").is_err());
        assert!(events_dir_for("").is_err());
    }

    #[test]
    #[serial_test::serial]
    fn filtering_over_many_event_files_does_not_spend_the_limit_on_excluded_rows() {
        let home = crate::test_utils::SandboxHome::new();
        let events = home.path().join(".openhands/sessions/s1/events");
        fs::create_dir_all(&events).unwrap();
        for i in 0..270 {
            let mut event = user_event();
            event["id"] = json!(i);
            fs::write(events.join(format!("{i}.json")), event.to_string()).unwrap();
        }
        let mut answer = assistant_event();
        answer["args"]["content"] = json!("run ls");
        answer["id"] = json!(270);
        fs::write(events.join("270.json"), answer.to_string()).unwrap();
        let filters = json!({"sessionIds":["s1"],"messageType":"assistant"});
        let hits = search_with_filters("run ls", 1, &SearchFilters::parse(&filters));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].uuid, "s1-270");
        assert_eq!(search("run ls", 1).unwrap()[0].uuid, "s1-0");
    }

    #[test]
    #[serial_test::serial]
    fn search_hits_carry_scanned_project_path() {
        let home = crate::test_utils::SandboxHome::new();
        let events = home.path().join(".openhands/sessions/s1/events");
        fs::create_dir_all(&events).unwrap();
        fs::write(events.join("1.json"), user_event().to_string()).unwrap();

        let projects = scan_projects().unwrap();
        assert_eq!(projects.len(), 1);
        let hits = search("run ls", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].project_path.as_ref(), Some(&projects[0].path));
    }
}
