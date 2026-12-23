//! Kiro provider (the Kiro CLI, formerly Amazon Q Developer CLI, and the Kiro
//! IDE's session store): three stores, one provider id (`kiro`).
//!
//! **The shapes of the two file stores below come from community parsers, not
//! from a real install** — no sample was available. Fields are read
//! defensively, unknown event kinds are skipped, and nothing is invented for a
//! field whose shape is not documented.
//!
//! 1. **Classic SQLite store** — `dirs::data_local_dir()/kiro-cli/data.sqlite3`,
//!    table `conversations_v2` (`key` = cwd, `conversation_id`, `value` = the
//!    `ConversationState` shared with Amazon Q, see [`super::q_conversation`],
//!    `created_at`/`updated_at`). Session ids are `kiro://<conversation_id>`.
//! 2. **CLI file store** — `<kiro_home>/sessions/cli/<id>.json` (header:
//!    `session_id`, `cwd`, `created_at`, `updated_at`, `title?`,
//!    `session_state.rts_model_state.model_info.model_id?`) and
//!    `<id>.jsonl` (events `{version, kind, data}` with `kind` one of `Prompt`,
//!    `AssistantMessage`, `ToolResults`, `Clear`; `data.content` is a list of
//!    `{kind: "text" | "toolUse" | "toolResult", data}` parts). Project = the
//!    header's `cwd`. Session ids are `kiro://cli/<id>`.
//! 3. **`sess_` file store** — `<kiro_home>/sessions/<workspace-hash>/sess_<uuid>/`
//!    with `session.json` (`id`, `title?`, `modelId`, `workspacePaths`,
//!    `createdAt`, `lastModifiedAt`, camelCase, RFC 3339) and `messages.jsonl`
//!    (events `{id?, timestamp, payload: {type, …}}`; `type` is `user`,
//!    `turn_start`, `assistant`, `tool_call`, `tool_result`,
//!    `session_metadata`, `usage_summary`, `turn_end`). Project =
//!    `workspacePaths[0]`. Session ids are `kiro://sess/<hash>/sess_<uuid>`.
//!
//! The Kiro home is `$KIRO_HOME` when that is an absolute path that is not a
//! filesystem root, the home directory or one of its ancestors, else `~/.kiro`
//! (`kiro_files::resolve_kiro_home`).
//!
//! # Evidence
//! - Kiro docs, <https://kiro.dev/docs/reference/settings> (Environment
//!   variables): "`KIRO_HOME` … In V3, it overrides the global Kiro directory
//!   for configuration, sign-ins, sessions, and agent state. A filesystem
//!   root, your home directory, one of its ancestors, or a relative path falls
//!   back to `~/.kiro`."
//! - <https://kiro.dev/docs/cli/chat/session-management>: sessions are saved
//!   every turn, per directory; the session id is a UUID; the dashboard
//!   searches "local V2 and V3 transcripts".
//! - `junhoyeo/tokscale` @ `b265e836c58f085f50a836525aa60b8d45bd8d57`,
//!   `crates/tokscale-core/src/sessions/kiro.rs` (CLI store, `sess_` store).
//! - `getagentseal/codeburn` @ `3d6fea4408a1c6d838fd902f6fa37a661a8d7bf8`,
//!   `src/providers/kiro.ts`, `docs/providers/kiro.md`,
//!   `tests/providers/kiro.test.ts` (both file stores).
//! - `seanthegeek/doubleagent` `research/kiro.md` (Kiro CLI home layout; the
//!   `sess_` store is written by the IDE and by the CLI's v3 session store).
//!
//! # Mapping
//! Both file stores map to the viewer's Claude-shaped messages: user text,
//! assistant text, `thinking`, `tool_use` (id, name, input) and `tool_result`
//! (paired by the tool-use id; `is_error` from CLI `status: "error"` / `sess_`
//! `success: false`). The session's message count is the number of messages
//! shown.
//!
//! - **CLI** — one event is one message. `ToolResults` become a user message of
//!   `tool_result` blocks (a result's `text` entries as is, `json` entries as
//!   JSON text). `Clear` (the `/clear` marker) is shown as a `local_command`
//!   notice reading `/clear`, so a context reset is visible; it counts as a
//!   message. Content parts of other kinds are not shown. Only `Prompt`
//!   carries `meta.timestamp` in the community fixtures; other events take the
//!   latest time seen.
//! - **`sess_`** — events arrive one block at a time and are merged:
//!   consecutive `assistant` (`operationType: "Reasoning"` is a `thinking`
//!   block) and `tool_call` events form one assistant message, consecutive
//!   `tool_result` events one user message; `turn_start`/`turn_end` close it.
//!   The `tool_call` payload's argument field is not documented, so the
//!   `tool_use` input is every payload field other than `type`, `toolName`,
//!   `name`, `toolCallId` and `executionId` (an empty object when there is
//!   none). Lines without a `payload` are read as the flat
//!   `{"role": "user" | "assistant", "content": "…"}` form of the same file
//!   (the one flat shape tokscale's fixtures show) and nothing else flat.
//!   `session_metadata`, `usage_summary` and unknown types are skipped.
//!
//! Files are opened read-only through the shared no-symlink opener and size
//! capped; a session's address names its files under the store root and never
//! carries a path.

use crate::commands::session::SearchFilters;
use crate::models::{ClaudeMessage, ClaudeProject, ClaudeSession};
use crate::providers::kiro_files::{self, StoredSession};
use crate::providers::q_conversation;
use crate::providers::ProviderInfo;
use crate::utils::{ms_to_iso, search_json_value_case_insensitive};
use chrono::DateTime;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const PROVIDER: &str = "kiro";
const SCHEME: &str = "kiro://";
/// Project key of file-store sessions that name no working directory.
const UNKNOWN_PROJECT: &str = "(unknown)";
const SUMMARY_MAX_CHARS: usize = 100;

/// Detect a Kiro installation: the Classic SQLite store or either file store.
pub fn detect() -> Option<ProviderInfo> {
    detect_in(get_db_path().as_deref(), kiro_files::kiro_home().as_deref())
}

fn detect_in(db: Option<&Path>, home: Option<&Path>) -> Option<ProviderInfo> {
    let db_present = db.is_some_and(Path::is_file);
    let files_present = home.is_some_and(kiro_files::has_sessions);
    // The SQLite directory is the root when its database is there, the
    // sessions directory when only file stores are; the SQLite directory is
    // the default when neither is.
    let base = if db_present || !files_present {
        db.and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(|| home.map(kiro_files::sessions_dir))?
    } else {
        kiro_files::sessions_dir(home?)
    };
    Some(ProviderInfo {
        id: PROVIDER.to_string(),
        display_name: "Kiro".to_string(),
        base_path: base.to_string_lossy().to_string(),
        is_available: db_present || files_present,
    })
}

pub(super) fn get_db_path() -> Option<PathBuf> {
    // data_local_dir(): macOS ~/Library/Application Support, Linux ~/.local/share,
    // Windows %LOCALAPPDATA% — matches upstream kiro-cli (dirs::data_local_dir).
    // (Previously hardcoded Windows to AppData/Roaming, which was wrong.)
    Some(
        dirs::data_local_dir()?
            .join("kiro-cli")
            .join("data.sqlite3"),
    )
}

/// The Classic database, `None` when it is not there (the file stores may
/// still be).
fn open_db() -> Result<Option<Connection>, String> {
    let path = get_db_path().ok_or("Kiro CLI not found")?;
    if !path.is_file() {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("Failed to open Kiro DB: {e}"))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| format!("Failed to set busy timeout: {e}"))?;
    Ok(Some(conn))
}

/// [`open_db`], where a database that cannot be opened is logged and left out
/// when a file store is there to read instead.
fn open_db_or_files(home: Option<&Path>) -> Result<Option<Connection>, String> {
    open_db().or_else(|error| {
        if home.is_some_and(kiro_files::has_sessions) {
            log::warn!("Kiro: {error}; reading the file stores only");
            Ok(None)
        } else {
            Err(error)
        }
    })
}

/// `data.sqlite3`'s modification time, the time of a row that has none.
fn db_mtime_iso() -> String {
    get_db_path()
        .and_then(|path| std::fs::metadata(path).ok())
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| ms_to_iso(u64::try_from(elapsed.as_millis()).unwrap_or(0)))
        .unwrap_or_default()
}

/// A `created_at` / `updated_at` cell as epoch milliseconds. Integers (what
/// Kiro writes) and reals are taken as they are; text may be a number or an
/// RFC 3339 time. Anything else (NULL, a blob, negative, unparsable, or not a
/// date at all such as `1e30`) is `None`, never an error: a row is not dropped
/// for its timestamp (#846).
fn sql_time_ms(row: &rusqlite::Row<'_>, column: usize) -> Option<u64> {
    let ms = match row.get_ref(column).ok()? {
        ValueRef::Integer(value) => u64::try_from(value).ok(),
        ValueRef::Real(value) => (value.is_finite() && value >= 0.0).then_some(value as u64),
        ValueRef::Text(bytes) => text_time_ms(std::str::from_utf8(bytes).ok()?),
        ValueRef::Null | ValueRef::Blob(_) => None,
    }?;
    representable_ms(ms)
}

fn text_time_ms(text: &str) -> Option<u64> {
    let text = text.trim();
    if let Ok(number) = text.parse::<f64>() {
        return (number.is_finite() && number >= 0.0).then_some(number as u64);
    }
    let parsed = DateTime::parse_from_rfc3339(text).ok()?;
    u64::try_from(parsed.timestamp_millis()).ok()
}

/// `ms` when it is a date the viewer can show.
fn representable_ms(ms: u64) -> Option<u64> {
    i64::try_from(ms)
        .ok()
        .and_then(DateTime::from_timestamp_millis)
        .map(|_| ms)
}

/// A Classic result, where a failed query is logged and left out when the
/// file stores can serve the request; with no file store to fall back on the
/// error stands. Both stores succeeding are merged by the callers.
fn classic_or_files<T: Default>(
    classic: Result<T, String>,
    files_present: impl FnOnce() -> bool,
) -> Result<T, String> {
    classic.or_else(|error| {
        if files_present() {
            log::warn!("Kiro: Classic store unreadable ({error}); using the file stores only");
            Ok(T::default())
        } else {
            Err(error)
        }
    })
}

/// ISO time of an optional epoch-ms, or `fallback`.
fn iso_or(ms: Option<u64>, fallback: &str) -> String {
    ms.map_or_else(|| fallback.to_string(), ms_to_iso)
}

/// Project identity for a `conversations_v2.key` — shared by scan and search
/// so search hits group under the scanned project (#672).
fn project_path_for(key: &str) -> String {
    format!("{SCHEME}{key}")
}

/// Display name for a `conversations_v2.key` (its folder leaf).
fn project_name_for(key: &str) -> String {
    PathBuf::from(key)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}

/// A working directory as a project key: trailing separators dropped, so
/// `/work/app/` and `/work/app` are one folder.
fn normalize_key(key: &str) -> String {
    let trimmed = key.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        key.to_string()
    } else {
        trimmed.to_string()
    }
}

/// `normalized key → key` of the SQLite projects, so file-store sessions of
/// the same folder join the existing project (and its stable path).
fn sqlite_key_map<'a>(keys: impl Iterator<Item = &'a str>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for key in keys {
        map.entry(normalize_key(key))
            .or_insert_with(|| key.to_string());
    }
    map
}

/// The project key of a file-store session: the SQLite key of the same folder
/// when there is one, else its working directory, else [`UNKNOWN_PROJECT`].
fn project_key_for(keys: &HashMap<String, String>, cwd: Option<&str>) -> String {
    let Some(cwd) = cwd else {
        return UNKNOWN_PROJECT.to_string();
    };
    let normalized = normalize_key(cwd);
    keys.get(&normalized).cloned().unwrap_or(normalized)
}

/// Scan Kiro projects (grouped by cwd/key), across all stores.
pub fn scan_projects() -> Result<Vec<ClaudeProject>, String> {
    let home = kiro_files::kiro_home();
    let conn = open_db_or_files(home.as_deref())?;
    scan_all(conn.as_ref(), home.as_deref(), &db_mtime_iso())
}

fn scan_all(
    conn: Option<&Connection>,
    home: Option<&Path>,
    fallback: &str,
) -> Result<Vec<ClaudeProject>, String> {
    let files = home.map(kiro_files::list_sessions).unwrap_or_default();
    let mut projects = match conn {
        Some(conn) => classic_or_files(scan_conn(conn, fallback), || !files.is_empty())?,
        None => Vec::new(),
    };
    if !files.is_empty() {
        merge_file_projects(&mut projects, &files);
        projects.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
    }
    Ok(projects)
}

/// Add the file-store sessions to the SQLite projects of the same folder, and
/// a project of their own for the rest.
fn merge_file_projects(projects: &mut Vec<ClaudeProject>, files: &[StoredSession]) {
    let keys = sqlite_key_map(projects.iter().map(|p| p.actual_path.as_str()));
    let mut index: HashMap<String, usize> = projects
        .iter()
        .enumerate()
        .map(|(i, p)| (p.actual_path.clone(), i))
        .collect();
    for session in files {
        let key = project_key_for(&keys, session.cwd.as_deref());
        let last = session.last_time().map(kiro_files::iso).unwrap_or_default();
        if let Some(&i) = index.get(&key) {
            let project = &mut projects[i];
            project.session_count += 1;
            if last > project.last_modified {
                project.last_modified = last;
            }
            continue;
        }
        index.insert(key.clone(), projects.len());
        projects.push(ClaudeProject {
            name: project_name_for(&key),
            path: project_path_for(&key),
            actual_path: if key == UNKNOWN_PROJECT {
                String::new()
            } else {
                key
            },
            session_count: 1,
            message_count: 0,
            last_modified: last,
            git_info: None,
            provider: Some(PROVIDER.to_string()),
            storage_type: Some("jsonl".to_string()),
            custom_directory_label: None,
        });
    }
}

/// The Classic projects, newest first (ties by key): one per `key`, with its
/// number of conversations and its latest `updated_at`, taken over the parsed
/// times (SQLite's `MAX` would compare an integer with text).
fn scan_conn(conn: &Connection, fallback: &str) -> Result<Vec<ClaudeProject>, String> {
    let mut stmt = conn
        .prepare("SELECT key, updated_at FROM conversations_v2")
        .map_err(|e| e.to_string())?;

    let rows = stmt
        .query_map([], |row| {
            let key: String = row.get(0)?;
            Ok((key, sql_time_ms(row, 1)))
        })
        .map_err(|e| e.to_string())?;

    // (key, conversations, latest update)
    let mut grouped: Vec<(String, usize, Option<u64>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for row in rows {
        let (key, updated) = match row {
            Ok(row) => row,
            Err(error) => {
                log::warn!("Kiro: skipped a conversations_v2 row: {error}");
                continue;
            }
        };
        let i = *index.entry(key.clone()).or_insert_with(|| {
            grouped.push((key, 0, None));
            grouped.len() - 1
        });
        grouped[i].1 += 1;
        grouped[i].2 = grouped[i].2.max(updated);
    }
    let mut projects: Vec<ClaudeProject> = grouped
        .into_iter()
        .map(|(key, count, updated)| ClaudeProject {
            name: project_name_for(&key),
            path: project_path_for(&key),
            actual_path: key,
            session_count: count,
            message_count: 0,
            last_modified: iso_or(updated, fallback),
            git_info: None,
            provider: Some(PROVIDER.to_string()),
            storage_type: Some("sqlite".to_string()),
            custom_directory_label: None,
        })
        .collect();
    // Newest first by the time the project shows (a project without a valid
    // update shows the fallback), ties by key. The times share one format.
    projects.sort_by(|a, b| {
        b.last_modified
            .cmp(&a.last_modified)
            .then_with(|| a.actual_path.cmp(&b.actual_path))
    });
    Ok(projects)
}

/// Load sessions for a Kiro project, across all stores.
pub fn load_sessions(
    project_path: &str,
    _exclude_sidechain: bool,
) -> Result<Vec<ClaudeSession>, String> {
    let key = project_path.strip_prefix(SCHEME).unwrap_or(project_path);
    let home = kiro_files::kiro_home();
    let conn = open_db_or_files(home.as_deref())?;
    sessions_all(conn.as_ref(), home.as_deref(), key, &db_mtime_iso())
}

fn sessions_all(
    conn: Option<&Connection>,
    home: Option<&Path>,
    key: &str,
    fallback: &str,
) -> Result<Vec<ClaudeSession>, String> {
    let stored = home.map(kiro_files::list_sessions).unwrap_or_default();
    let mut sessions = match conn {
        Some(conn) => {
            classic_or_files(sqlite_sessions(conn, key, fallback), || !stored.is_empty())?
        }
        None => Vec::new(),
    };
    if let Some(home) = home {
        // The project a file session belongs to is decided as the scan decides
        // it, so a folder Classic knows under two spellings lists (and counts)
        // it under one.
        let keys = conn
            .map(|conn| sqlite_keys(conn, fallback))
            .unwrap_or_default();
        let project_name = project_name_for(key);
        sessions.extend(
            stored
                .iter()
                .filter(|s| project_key_for(&keys, s.cwd.as_deref()) == key)
                .filter_map(|stored| file_session(home, stored, &project_name)),
        );
    }
    sessions.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
    Ok(sessions)
}

fn sqlite_sessions(
    conn: &Connection,
    key: &str,
    fallback: &str,
) -> Result<Vec<ClaudeSession>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT conversation_id, value, created_at, updated_at
             FROM conversations_v2 WHERE key = ?1 ORDER BY updated_at DESC",
        )
        .map_err(|e| e.to_string())?;

    let project_name = project_name_for(key);

    let rows = stmt
        .query_map([key], |row| {
            let conv_id: String = row.get(0)?;
            let value: String = row.get(1)?;
            Ok((conv_id, value, sql_time_ms(row, 2), sql_time_ms(row, 3)))
        })
        .map_err(|e| e.to_string())?;

    let mut sessions = Vec::new();
    for row in rows {
        let (conv_id, value, created, updated) = match row {
            Ok(row) => row,
            Err(error) => {
                log::warn!("Kiro: skipped a conversations_v2 row of {key}: {error}");
                continue;
            }
        };
        let Ok(json) = serde_json::from_str::<Value>(&value) else {
            continue;
        };
        let Some(history) = json.get("history").and_then(Value::as_array) else {
            continue;
        };
        // The messages the session shows: a history entry is a user turn and
        // an assistant turn, either of which may show nothing.
        let msg_count = q_conversation::history_stats(&json).0;

        // Extract summary from first user prompt
        let summary = history.first().and_then(|h| {
            h.get("user")?
                .get("content")?
                .get("Prompt")?
                .get("prompt")?
                .as_str()
                .map(|s| s.chars().take(SUMMARY_MAX_CHARS).collect::<String>())
        });

        let has_tool_use = history
            .iter()
            .any(|h| h.get("assistant").and_then(|a| a.get("ToolUse")).is_some());

        sessions.push(ClaudeSession {
            session_id: format!("{SCHEME}{conv_id}"),
            actual_session_id: conv_id.clone(),
            // Must be the conversation id (not the project key) — load_messages
            // strips `kiro://` and queries `WHERE conversation_id = ?` (#324).
            file_path: format!("{SCHEME}{conv_id}"),
            project_name: project_name.clone(),
            message_count: msg_count,
            first_message_time: iso_or(created.or(updated), fallback),
            last_message_time: iso_or(updated.or(created), fallback),
            last_modified: iso_or(updated.or(created), fallback),
            has_tool_use,
            has_errors: false,
            summary,
            is_renamed: false,
            provider: Some(PROVIDER.to_string()),
            storage_type: Some("sqlite".to_string()),
            entrypoint: None,
        });
    }

    Ok(sessions)
}

/// A file-store session as a list row; `None` when its transcript cannot be
/// read (logged).
fn file_session(home: &Path, stored: &StoredSession, project_name: &str) -> Option<ClaudeSession> {
    let messages = match kiro_files::messages_for(home, stored) {
        Ok(messages) => messages,
        Err(error) => {
            log::warn!("Kiro session {} skipped: {error}", stored.locator);
            return None;
        }
    };
    let (has_tool_use, has_errors) = q_conversation::session_flags(&messages);
    let summary = stored.title.clone().or_else(|| first_user_text(&messages));
    let message_time = |first: bool| {
        let mut times = messages
            .iter()
            .map(|m| m.timestamp.as_str())
            .filter(|t| !t.is_empty());
        if first {
            times.next()
        } else {
            times.next_back()
        }
        .map(str::to_string)
    };
    let modified = stored.modified.map(kiro_files::iso);
    let first = stored
        .created
        .or(stored.updated)
        .map(kiro_files::iso)
        .or_else(|| message_time(true))
        .or_else(|| modified.clone())
        .unwrap_or_default();
    let last = stored
        .updated
        .or(stored.created)
        .map(kiro_files::iso)
        .or_else(|| message_time(false))
        .or(modified)
        .unwrap_or_default();
    Some(ClaudeSession {
        session_id: format!("{SCHEME}{}", stored.locator),
        actual_session_id: stored.actual_id.clone(),
        file_path: format!("{SCHEME}{}", stored.locator),
        project_name: project_name.to_string(),
        message_count: messages.len(),
        first_message_time: first,
        last_message_time: last.clone(),
        last_modified: last,
        has_tool_use,
        has_errors,
        summary,
        is_renamed: false,
        provider: Some(PROVIDER.to_string()),
        storage_type: Some("jsonl".to_string()),
        entrypoint: None,
    })
}

/// The first line of the first user text, shortened.
fn first_user_text(messages: &[ClaudeMessage]) -> Option<String> {
    messages
        .iter()
        .filter(|m| m.role.as_deref() == Some("user"))
        .filter_map(|m| m.content.as_ref()?.as_array())
        .flatten()
        .find_map(|block| block.get("text")?.as_str())
        .map(|text| text.chars().take(SUMMARY_MAX_CHARS).collect())
}

/// Load messages from a Kiro conversation: a SQLite conversation id, or a
/// file-store session address.
pub fn load_messages(session_path: &str) -> Result<Vec<ClaudeMessage>, String> {
    let tail = session_path.strip_prefix(SCHEME).unwrap_or(session_path);
    if kiro_files::is_locator(tail) {
        let home = kiro_files::kiro_home().ok_or("Kiro home directory not found")?;
        return kiro_files::load_messages(&home, tail);
    }
    let conn = open_db()?.ok_or("Kiro CLI database not found")?;
    sqlite_messages(&conn, tail)
}

fn sqlite_messages(conn: &Connection, conv_id: &str) -> Result<Vec<ClaudeMessage>, String> {
    let value: String = conn
        .query_row(
            "SELECT value FROM conversations_v2 WHERE conversation_id = ?1",
            [conv_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("Conversation not found: {e}"))?;

    Ok(q_conversation::parse_history(PROVIDER, &value, conv_id))
}

/// Search across all Kiro conversations, in every store.
pub fn search(query: &str, limit: usize) -> Result<Vec<ClaudeMessage>, String> {
    search_with_filters(query, limit, &SearchFilters::unrestricted())
}

pub(crate) fn search_with_filters(
    query: &str,
    limit: usize,
    filters: &SearchFilters<'_>,
) -> Result<Vec<ClaudeMessage>, String> {
    if query.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let home = kiro_files::kiro_home();
    let conn = open_db_or_files(home.as_deref())?;
    search_all(
        conn.as_ref(),
        home.as_deref(),
        query,
        limit,
        &db_mtime_iso(),
        filters,
    )
}

fn search_all(
    conn: Option<&Connection>,
    home: Option<&Path>,
    query: &str,
    limit: usize,
    fallback: &str,
    filters: &SearchFilters<'_>,
) -> Result<Vec<ClaudeMessage>, String> {
    let mut results = match conn {
        Some(conn) => classic_or_files(search_conn(conn, query, limit, filters), || {
            home.is_some_and(kiro_files::has_sessions)
        })?,
        None => Vec::new(),
    };
    let Some(home) = home.filter(|_| results.len() < limit) else {
        return Ok(results);
    };
    let keys = conn
        .map(|conn| sqlite_keys(conn, fallback))
        .unwrap_or_default();
    let query_lower = query.to_lowercase();
    for stored in kiro_files::list_sessions(home) {
        if results.len() >= limit {
            break;
        }
        let project_key = project_key_for(&keys, stored.cwd.as_deref());
        let project_name = project_name_for(&project_key);
        let project_path = project_path_for(&project_key);
        if !filters.matches_project(Some(&project_path), Some(&project_name)) {
            continue;
        }
        let messages = match kiro_files::messages_for(home, &stored) {
            Ok(messages) => messages,
            Err(error) => {
                log::warn!("Kiro session {} not searched: {error}", stored.locator);
                continue;
            }
        };
        for mut message in messages {
            if results.len() >= limit {
                break;
            }
            if !filters.matches_message(&message) {
                continue;
            }
            let hit = message
                .content
                .as_ref()
                .is_some_and(|c| search_json_value_case_insensitive(c, &query_lower));
            if hit {
                message.project_name = Some(project_name.clone());
                message.project_path = Some(project_path.clone());
                results.push(message);
            }
        }
    }
    Ok(results)
}

/// `normalized key → key` of the Classic projects, chosen in the order the
/// project list shows them ([`scan_conn`]'s), so the scan, the session list
/// and search name the same project for a folder spelled two ways.
fn sqlite_keys(conn: &Connection, fallback: &str) -> HashMap<String, String> {
    scan_conn(conn, fallback)
        .map(|projects| sqlite_key_map(projects.iter().map(|p| p.actual_path.as_str())))
        .unwrap_or_default()
}

fn search_conn(
    conn: &Connection,
    query: &str,
    limit: usize,
    filters: &SearchFilters<'_>,
) -> Result<Vec<ClaudeMessage>, String> {
    let pattern = format!("%{query}%");
    let query_lower = query.to_lowercase();

    let mut stmt = conn
        .prepare("SELECT key, conversation_id, value FROM conversations_v2 WHERE value LIKE ?1")
        .map_err(|e| e.to_string())?;

    let mut results = Vec::new();

    let rows = stmt
        .query_map([&pattern], |row| {
            let key: String = row.get(0)?;
            let conv_id: String = row.get(1)?;
            let value: String = row.get(2)?;
            Ok((key, conv_id, value))
        })
        .map_err(|e| e.to_string())?;

    for row in rows.flatten() {
        let (key, conv_id, value) = row;
        let project_name = project_name_for(&key);
        let project_path = project_path_for(&key);
        if !filters.matches_session(&conv_id)
            || !filters.matches_project(Some(&project_path), Some(&project_name))
        {
            continue;
        }
        let json: Value = match serde_json::from_str(&value) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let history = match json.get("history").and_then(Value::as_array) {
            Some(h) => h,
            None => continue,
        };

        for (i, entry) in history.iter().enumerate() {
            if results.len() >= limit {
                return Ok(results);
            }
            if let Some(user) = entry.get("user") {
                if let Some(mut msg) =
                    q_conversation::convert_user_message(PROVIDER, user, &conv_id, i)
                {
                    if let Some(ref c) = msg.content {
                        if filters.matches_message(&msg)
                            && search_json_value_case_insensitive(c, &query_lower)
                        {
                            msg.project_name = Some(project_name.clone());
                            msg.project_path = Some(project_path.clone());
                            results.push(msg);
                        }
                    }
                }
            }
            if results.len() >= limit {
                return Ok(results);
            }
            if let Some(assistant) = entry.get("assistant") {
                if let Some(mut msg) =
                    q_conversation::convert_assistant_message(PROVIDER, assistant, &conv_id, i)
                {
                    if let Some(ref c) = msg.content {
                        if filters.matches_message(&msg)
                            && search_json_value_case_insensitive(c, &query_lower)
                        {
                            msg.project_name = Some(project_name.clone());
                            msg.project_path = Some(project_path.clone());
                            results.push(msg);
                        }
                    }
                }
            }
        }
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::fs;

    fn conn_with(rows: &[(&str, &str, &str, &str, &str)]) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        // No column types: text stays text, as in a store that wrote it so.
        conn.execute_batch(
            "CREATE TABLE conversations_v2 (key, conversation_id, value, created_at, updated_at);",
        )
        .unwrap();
        for (key, conv, value, created, updated) in rows {
            conn.execute(
                "INSERT INTO conversations_v2 VALUES (?1, ?2, ?3, ?4, ?5)",
                [key, conv, value, created, updated],
            )
            .unwrap();
        }
        conn
    }

    const NEEDLE_VALUE: &str =
        r#"{"history":[{"user":{"content":{"Prompt":{"prompt":"needle here"}}}}]}"#;

    #[test]
    fn search_hits_carry_scanned_project_path_for_same_named_keys() {
        let conn = conn_with(&[
            ("/work/client-a/app", "ca", NEEDLE_VALUE, "1", "2"),
            ("/work/client-b/app", "cb", NEEDLE_VALUE, "1", "2"),
        ]);

        let projects = scan_conn(&conn, "").unwrap();
        let path_of = |key: &str| {
            projects
                .iter()
                .find(|p| p.actual_path == key)
                .map(|p| p.path.clone())
                .unwrap()
        };
        let a = path_of("/work/client-a/app");
        let b = path_of("/work/client-b/app");
        assert_ne!(a, b);

        let hits = search_conn(&conn, "needle", 10, &SearchFilters::unrestricted()).unwrap();
        assert_eq!(hits.len(), 2);
        for hit in &hits {
            let expected = if hit.session_id == "ca" { &a } else { &b };
            assert_eq!(hit.project_path.as_ref(), Some(expected));
            assert_eq!(hit.project_name.as_deref(), Some("app"));
        }
    }

    // ---- fix 3: the SQLite message count ----------------------------------

    /// Two history entries (a tool-use round trip, then a plain answer): four
    /// messages, which is what the session shows, not `history.len()` = 2.
    const TOOL_VALUE: &str = r#"{"history":[
        {"user":{"content":{"Prompt":{"prompt":"list files"}},"timestamp":"2026-05-01T10:00:00Z"},
         "assistant":{"ToolUse":{"message_id":"m1","content":"Listing","tool_uses":[{"id":"t1","name":"execute_bash","args":{"command":"ls"}}]}}},
        {"user":{"content":{"ToolUseResults":{"tool_use_results":[{"tool_use_id":"t1","content":[{"Text":"a.txt"}],"status":"Success"}]}}},
         "assistant":{"Response":{"message_id":"m2","content":"Done"}}}
    ]}"#;

    #[test]
    fn sqlite_message_count_is_messages_shown_not_history_entries() {
        let conn = conn_with(&[(
            "/work/app",
            "conv-1",
            TOOL_VALUE,
            "1777629600000",
            "1777629900000",
        )]);
        let sessions = sqlite_sessions(&conn, "/work/app", "").unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].message_count, 4);
        assert_eq!(
            sqlite_messages(&conn, "conv-1").unwrap().len(),
            sessions[0].message_count
        );
        assert!(sessions[0].has_tool_use);
        assert_eq!(sessions[0].session_id, "kiro://conv-1");
        assert_eq!(sessions[0].first_message_time, "2026-05-01T10:00:00.000Z");
    }

    // ---- fix 4: text timestamps -------------------------------------------

    #[test]
    fn rows_with_text_or_missing_timestamps_are_kept() {
        let conn = conn_with(&[
            // RFC 3339 text, numeric text, an integer, and a NULL-ish text.
            (
                "/work/app",
                "c-rfc",
                NEEDLE_VALUE,
                "2026-05-01T10:00:00Z",
                "2026-05-01T10:05:00Z",
            ),
            (
                "/work/app",
                "c-num",
                NEEDLE_VALUE,
                "1777629600000",
                "1777629900000",
            ),
            (
                "/work/app",
                "c-garbage",
                NEEDLE_VALUE,
                "not a time",
                "also not",
            ),
        ]);
        conn.execute(
            "INSERT INTO conversations_v2 VALUES ('/work/app', 'c-int', ?1, 1777629600000, 1777629900000)",
            [NEEDLE_VALUE],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversations_v2 VALUES ('/work/app', 'c-null', ?1, NULL, NULL)",
            [NEEDLE_VALUE],
        )
        .unwrap();

        let sessions = sqlite_sessions(&conn, "/work/app", "FALLBACK").unwrap();
        assert_eq!(sessions.len(), 5);
        let by_id = |id: &str| sessions.iter().find(|s| s.actual_session_id == id).unwrap();
        for id in ["c-rfc", "c-num", "c-int"] {
            assert_eq!(
                by_id(id).first_message_time,
                "2026-05-01T10:00:00.000Z",
                "{id}"
            );
            assert_eq!(by_id(id).last_modified, "2026-05-01T10:05:00.000Z", "{id}");
        }
        assert_eq!(by_id("c-garbage").last_modified, "FALLBACK");
        assert_eq!(by_id("c-null").first_message_time, "FALLBACK");

        let projects = scan_conn(&conn, "FALLBACK").unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].session_count, 5);
    }

    // ---- KIRO_HOME --------------------------------------------------------

    #[test]
    fn kiro_home_follows_the_documented_fallback_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("users").join("me");
        let custom = tmp.path().join("kiro-data");
        let default = home.join(".kiro");
        let resolve = |env: Option<&OsStr>| kiro_files::resolve_kiro_home(env, Some(&home));

        assert_eq!(resolve(None), Some(default.clone()));
        assert_eq!(resolve(Some(OsStr::new(""))), Some(default.clone()));
        assert_eq!(resolve(Some(custom.as_os_str())), Some(custom.clone()));
        // A relative path, the home directory (with or without a trailing
        // separator), an ancestor of it, and a filesystem root all fall back.
        assert_eq!(
            resolve(Some(OsStr::new("kiro-data"))),
            Some(default.clone())
        );
        assert_eq!(resolve(Some(home.as_os_str())), Some(default.clone()));
        let mut with_sep = home.clone().into_os_string();
        with_sep.push(std::path::MAIN_SEPARATOR_STR);
        assert_eq!(resolve(Some(&with_sep)), Some(default.clone()));
        assert_eq!(
            resolve(Some(home.parent().unwrap().as_os_str())),
            Some(default.clone())
        );
        let root = tmp.path().ancestors().last().unwrap().to_path_buf();
        assert_eq!(resolve(Some(root.as_os_str())), Some(default.clone()));
        // A folder inside home is fine.
        let inside = home.join("custom");
        assert_eq!(resolve(Some(inside.as_os_str())), Some(inside.clone()));
        // `..` is resolved before the home-directory rule: `home/work/..` is
        // the home directory, `home/work/../other` is `home/other`.
        let dotdot = home.join("work").join("..");
        assert_eq!(resolve(Some(dotdot.as_os_str())), Some(default.clone()));
        let sibling = home.join("work").join("..").join("other");
        assert_eq!(resolve(Some(sibling.as_os_str())), Some(home.join("other")));
        let above = home.join("..");
        assert_eq!(resolve(Some(above.as_os_str())), Some(default.clone()));
        // No home directory: only an acceptable KIRO_HOME resolves.
        assert_eq!(kiro_files::resolve_kiro_home(None, None), None);
        assert_eq!(
            kiro_files::resolve_kiro_home(Some(custom.as_os_str()), None),
            Some(custom)
        );
    }

    // ---- file stores ------------------------------------------------------

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A Kiro home with one CLI session and one `sess_` session, both in
    /// `/work/app` (the CLI one with a trailing slash), plus a `sess_` session
    /// of another folder.
    fn kiro_home_fixture() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let sessions = tmp.path().join("sessions");
        write(
            &sessions.join("cli/cli-1.json"),
            r#"{"session_id":"cli-1","cwd":"/work/app/","created_at":"2026-05-01T10:00:00Z",
                "updated_at":"2026-05-01T10:05:00Z","title":"Fix the build",
                "session_state":{"rts_model_state":{"model_info":{"model_id":"claude-sonnet-4","context_window_tokens":200000}}}}"#,
        );
        let events = [
            r#"{"version":"v1","kind":"Prompt","data":{"message_id":"p1","content":[{"kind":"text","data":"please run needle"}],"meta":{"timestamp":1777629600.5}}}"#,
            r#"{"version":"v1","kind":"AssistantMessage","data":{"message_id":"a1","content":[{"kind":"text","data":"Running it"},{"kind":"toolUse","data":{"toolUseId":"t1","name":"shell","input":{"command":"ls"}}}]}}"#,
            r#"{"version":"v1","kind":"ToolResults","data":{"message_id":"r1","content":[{"kind":"toolResult","data":{"toolUseId":"t1","content":[{"kind":"text","data":"a.txt"}],"status":"success"}}]}}"#,
            r#"{"version":"1","kind":"AssistantMessage","data":{"message_id":"a2","content":[{"kind":"toolUse","data":{"toolUseId":"t2","name":"shell","input":{"command":"boom"}}}]}}"#,
            r#"{"version":"v1","kind":"ToolResults","data":{"message_id":"r2","content":[{"kind":"toolResult","data":{"toolUseId":"t2","content":[{"kind":"json","data":{"exit":1}}],"status":"error"}}]}}"#,
            r#"{"version":"v1","kind":"Clear","data":{"message_id":"c1"}}"#,
            r#"{"version":"v1","kind":"Prompt","data":{"message_id":"p2","content":[{"kind":"text","data":"fresh start"},{"kind":"image","data":"ignored"}],"meta":{"timestamp":1777629900}}}"#,
            r#"{"version":"v1","kind":"Mystery","data":{}}"#,
            "not json at all",
        ];
        write(&sessions.join("cli/cli-1.jsonl"), &events.join("\n"));

        write(
            &sessions.join("ws1/sess_one/session.json"),
            r#"{"id":"sess-uuid-1","title":"IDE chat","modelId":"claude-opus","workspacePaths":["/work/app","/elsewhere"],
                "createdAt":"2026-05-02T09:00:00Z","lastModifiedAt":"2026-05-02T09:30:00Z"}"#,
        );
        let events = [
            r#"{"id":"s0","timestamp":"2026-05-02T09:00:00Z","payload":{"type":"session_start","agentType":"vibe"}}"#,
            r#"{"id":"u1","timestamp":"2026-05-02T09:00:01Z","payload":{"type":"user","content":"find the needle"}}"#,
            r#"{"id":"ts1","timestamp":"2026-05-02T09:00:02Z","payload":{"type":"turn_start","executionId":"e1"}}"#,
            r#"{"id":"th1","timestamp":"2026-05-02T09:00:03Z","payload":{"type":"assistant","operationType":"Reasoning","content":"hmm","executionId":"e1"}}"#,
            r#"{"id":"as1","timestamp":"2026-05-02T09:00:04Z","payload":{"type":"assistant","operationType":"Say","content":"Looking","executionId":"e1"}}"#,
            r#"{"id":"tc1","timestamp":"2026-05-02T09:00:05Z","payload":{"type":"tool_call","toolName":"grep","toolCallId":"c1","args":{"pattern":"needle"},"executionId":"e1"}}"#,
            r#"{"id":"tr1","timestamp":"2026-05-02T09:00:06Z","payload":{"type":"tool_result","toolCallId":"c1","content":"src/a.rs:1","success":true,"executionId":"e1"}}"#,
            r#"{"id":"cm1","timestamp":"2026-05-02T09:00:06Z","payload":{"type":"session_metadata","key":"contextUsage","value":{"usagePercentage":1.5}}}"#,
            r#"{"id":"tc2","timestamp":"2026-05-02T09:00:07Z","payload":{"type":"tool_call","name":"write","toolCallId":"c2","executionId":"e1"}}"#,
            r#"{"id":"tr2","timestamp":"2026-05-02T09:00:08Z","payload":{"type":"tool_result","toolCallId":"c2","content":"denied","success":false,"executionId":"e1"}}"#,
            r#"{"id":"as2","timestamp":"2026-05-02T09:00:09Z","payload":{"type":"assistant","operationType":"Say","content":"Done","executionId":"e1"}}"#,
            r#"{"id":"us1","timestamp":"2026-05-02T09:00:10Z","payload":{"type":"usage_summary","promptTurnSummaries":[{"unit":"credit","usage":1}]}}"#,
            r#"{"id":"te1","timestamp":"2026-05-02T09:00:11Z","payload":{"type":"turn_end","executionId":"e1"}}"#,
            r#"{"role":"assistant","content":"flat line"}"#,
            r#"{"id":"x","timestamp":"2026-05-02T09:00:12Z","payload":{"type":"future_type","content":"skipped"}}"#,
        ];
        write(
            &sessions.join("ws1/sess_one/messages.jsonl"),
            &events.join("\n"),
        );

        write(
            &sessions.join("ws2/sess_two/session.json"),
            r#"{"id":"sess-uuid-2","workspacePaths":["/work/other"],"createdAt":"2026-04-01T00:00:00Z","lastModifiedAt":"2026-04-01T00:01:00Z"}"#,
        );
        write(
            &sessions.join("ws2/sess_two/messages.jsonl"),
            r#"{"timestamp":"2026-04-01T00:00:01Z","payload":{"type":"user","content":"other folder"}}"#,
        );
        tmp
    }

    fn blocks(message: &ClaudeMessage) -> &Vec<Value> {
        message.content.as_ref().and_then(Value::as_array).unwrap()
    }

    fn block_types(message: &ClaudeMessage) -> Vec<&str> {
        blocks(message)
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn cli_store_maps_prompts_tools_errors_and_clear() {
        let home = kiro_home_fixture();
        let messages = kiro_files::load_messages(home.path(), "cli/cli-1").unwrap();
        let roles: Vec<_> = messages.iter().map(|m| m.message_type.as_str()).collect();
        assert_eq!(
            roles,
            [
                "user",
                "assistant",
                "user",
                "assistant",
                "user",
                "system",
                "user"
            ]
        );

        assert_eq!(blocks(&messages[0])[0]["text"], "please run needle");
        assert_eq!(messages[0].timestamp, "2026-05-01T10:00:00.500Z");
        // Events without a time take the latest one seen.
        assert_eq!(messages[1].timestamp, "2026-05-01T10:00:00.500Z");
        assert_eq!(messages[1].model.as_deref(), Some("claude-sonnet-4"));

        assert_eq!(block_types(&messages[1]), ["text", "tool_use"]);
        let tool_use = &blocks(&messages[1])[1];
        assert_eq!(tool_use["id"], "t1");
        assert_eq!(tool_use["name"], "shell");
        assert_eq!(tool_use["input"]["command"], "ls");

        let ok = &blocks(&messages[2])[0];
        assert_eq!(ok["type"], "tool_result");
        assert_eq!(ok["tool_use_id"], "t1");
        assert_eq!(ok["content"], "a.txt");
        assert!(ok.get("is_error").is_none());

        let failed = &blocks(&messages[4])[0];
        assert_eq!(failed["tool_use_id"], "t2");
        assert_eq!(failed["content"], r#"{"exit":1}"#);
        assert_eq!(failed["is_error"], true);

        assert_eq!(messages[5].subtype.as_deref(), Some("local_command"));
        assert_eq!(messages[5].content, Some(Value::String("/clear".into())));
        // Only text parts of a prompt are shown.
        assert_eq!(blocks(&messages[6]).len(), 1);
        assert_eq!(messages[6].timestamp, "2026-05-01T10:05:00.000Z");
    }

    #[test]
    fn sess_store_merges_events_and_pairs_tools() {
        let home = kiro_home_fixture();
        let messages = kiro_files::load_messages(home.path(), "sess/ws1/sess_one").unwrap();
        let shape: Vec<_> = messages
            .iter()
            .map(|m| (m.message_type.as_str(), block_types(m)))
            .collect();
        assert_eq!(
            shape,
            vec![
                ("user", vec!["text"]),
                ("assistant", vec!["thinking", "text", "tool_use"]),
                ("user", vec!["tool_result"]),
                ("assistant", vec!["tool_use"]),
                ("user", vec!["tool_result"]),
                ("assistant", vec!["text"]),
                ("assistant", vec!["text"]),
            ]
        );
        assert_eq!(blocks(&messages[1])[0]["thinking"], "hmm");
        assert_eq!(messages[1].model.as_deref(), Some("claude-opus"));
        let call = &blocks(&messages[1])[2];
        assert_eq!(call["id"], "c1");
        assert_eq!(call["name"], "grep");
        // No documented argument field: every other payload field is shown.
        assert_eq!(
            call["input"],
            serde_json::json!({"args": {"pattern": "needle"}})
        );
        let result = &blocks(&messages[2])[0];
        assert_eq!(result["tool_use_id"], "c1");
        assert_eq!(result["content"], "src/a.rs:1");
        assert!(result.get("is_error").is_none());
        // `name` is read when `toolName` is absent; nothing left is {}.
        assert_eq!(blocks(&messages[3])[0]["name"], "write");
        assert_eq!(blocks(&messages[3])[0]["input"], serde_json::json!({}));
        assert_eq!(blocks(&messages[4])[0]["is_error"], true);
        assert_eq!(blocks(&messages[5])[0]["text"], "Done");
        // The flat `{role, content}` line.
        assert_eq!(blocks(&messages[6])[0]["text"], "flat line");
        assert_eq!(messages[0].timestamp, "2026-05-02T09:00:01.000Z");
        assert_eq!(messages[0].uuid, "u1");
    }

    #[test]
    fn project_and_sessions_group_file_stores_with_sqlite_by_folder() {
        let home = kiro_home_fixture();
        let conn = conn_with(&[(
            "/work/app",
            "conv-1",
            TOOL_VALUE,
            "1777629600000",
            "1777629900000",
        )]);

        let projects = scan_all(Some(&conn), Some(home.path()), "").unwrap();
        assert_eq!(projects.len(), 2, "{projects:?}");
        let app = projects
            .iter()
            .find(|p| p.actual_path == "/work/app")
            .unwrap();
        // The SQLite conversation, the CLI session (`/work/app/`) and the
        // `sess_` session (`workspacePaths[0]`), under the SQLite path.
        assert_eq!(app.path, "kiro:///work/app");
        assert_eq!(app.session_count, 3);
        assert_eq!(app.last_modified, "2026-05-02T09:30:00.000Z");
        let other = projects
            .iter()
            .find(|p| p.actual_path == "/work/other")
            .unwrap();
        assert_eq!(other.path, "kiro:///work/other");
        assert_eq!(other.storage_type.as_deref(), Some("jsonl"));
        assert_eq!(projects[0].actual_path, "/work/app", "newest project first");

        let sessions = sessions_all(Some(&conn), Some(home.path()), "/work/app", "").unwrap();
        let ids: Vec<_> = sessions.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "kiro://sess/ws1/sess_one",
                "kiro://conv-1",
                "kiro://cli/cli-1"
            ]
        );
        let sess = &sessions[0];
        assert_eq!(sess.actual_session_id, "sess-uuid-1");
        assert_eq!(sess.summary.as_deref(), Some("IDE chat"));
        assert_eq!(sess.message_count, 7);
        assert!(sess.has_tool_use && sess.has_errors);
        assert_eq!(sess.first_message_time, "2026-05-02T09:00:00.000Z");
        let cli = &sessions[2];
        assert_eq!(cli.actual_session_id, "cli-1");
        assert_eq!(cli.summary.as_deref(), Some("Fix the build"));
        assert_eq!(cli.message_count, 7);
        assert_eq!(cli.storage_type.as_deref(), Some("jsonl"));
        assert_eq!(cli.project_name, "app");
        // Existing SQLite ids and counts are unchanged in shape.
        assert_eq!(sessions[1].file_path, "kiro://conv-1");
        assert_eq!(sessions[1].storage_type.as_deref(), Some("sqlite"));

        let other = sessions_all(Some(&conn), Some(home.path()), "/work/other", "").unwrap();
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].file_path, "kiro://sess/ws2/sess_two");
        // A session without a title is summarized by its first prompt.
        assert_eq!(other[0].summary.as_deref(), Some("other folder"));

        // File stores alone (no SQLite database).
        let alone = scan_all(None, Some(home.path()), "").unwrap();
        assert_eq!(alone.len(), 2);
    }

    #[test]
    fn search_covers_every_store_and_keeps_project_paths() {
        let home = kiro_home_fixture();
        let conn = conn_with(&[("/work/app", "conv-1", NEEDLE_VALUE, "1", "2")]);

        let hits = search_all(
            Some(&conn),
            Some(home.path()),
            "NEEDLE",
            50,
            "",
            &SearchFilters::unrestricted(),
        )
        .unwrap();
        let mut ids: Vec<_> = hits.iter().map(|m| m.session_id.as_str()).collect();
        ids.sort_unstable();
        // SQLite prompt, CLI prompt, `sess_` user message, `sess_` tool call input.
        assert_eq!(ids, ["cli-1", "conv-1", "sess-uuid-1", "sess-uuid-1"]);
        for hit in &hits {
            assert_eq!(
                hit.project_path.as_deref(),
                Some("kiro:///work/app"),
                "{}",
                hit.session_id
            );
        }
        assert_eq!(
            search_all(
                Some(&conn),
                Some(home.path()),
                "needle",
                2,
                "",
                &SearchFilters::unrestricted()
            )
            .unwrap()
            .len(),
            2
        );
        // Tool results are searched too.
        let hits = search_all(
            None,
            Some(home.path()),
            "a.txt",
            10,
            "",
            &SearchFilters::unrestricted(),
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn detect_reports_any_store_and_a_sensible_base() {
        let home = kiro_home_fixture();
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("kiro-cli").join("data.sqlite3");

        // Only the file stores.
        let info = detect_in(Some(&db), Some(home.path())).unwrap();
        assert!(info.is_available);
        assert_eq!(info.display_name, "Kiro");
        assert_eq!(PathBuf::from(&info.base_path), home.path().join("sessions"));
        // Only the database.
        write(&db, "");
        let empty_home = tempfile::tempdir().unwrap();
        let info = detect_in(Some(&db), Some(empty_home.path())).unwrap();
        assert!(info.is_available);
        assert_eq!(PathBuf::from(&info.base_path), db.parent().unwrap());
        // Neither.
        fs::remove_file(&db).unwrap();
        let info = detect_in(Some(&db), Some(empty_home.path())).unwrap();
        assert!(!info.is_available);
        assert_eq!(PathBuf::from(&info.base_path), db.parent().unwrap());
        // An empty sessions directory is not a store.
        fs::create_dir_all(empty_home.path().join("sessions/cli")).unwrap();
        assert!(
            !detect_in(Some(&db), Some(empty_home.path()))
                .unwrap()
                .is_available
        );
    }

    #[test]
    fn locators_are_names_under_the_store_root_only() {
        let home = kiro_home_fixture();
        for bad in [
            "cli/../cli-1",
            "cli/.hidden",
            "cli/a/b",
            "sess/ws1/not_a_session",
            "sess/cli/sess_one",
            "sess/ws1",
            "cli/",
            "elsewhere/cli-1",
        ] {
            assert!(
                kiro_files::load_messages(home.path(), bad).is_err(),
                "{bad}"
            );
        }
        assert!(kiro_files::load_messages(home.path(), "cli/missing").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_transcript_is_never_read() {
        let home = kiro_home_fixture();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("secret.jsonl");
        write(
            &target,
            r#"{"version":"v1","kind":"Prompt","data":{"content":[{"kind":"text","data":"secret"}]}}"#,
        );
        std::os::unix::fs::symlink(&target, home.path().join("sessions/cli/linked.jsonl")).unwrap();

        assert!(kiro_files::list_sessions(home.path())
            .iter()
            .all(|s| s.locator != "cli/linked"));
        assert!(kiro_files::load_messages(home.path(), "cli/linked").is_err());
    }

    // ---- review fixes ------------------------------------------------------

    #[test]
    fn an_unrepresentable_time_is_no_time() {
        let conn = conn_with(&[("/work/app", "c1", NEEDLE_VALUE, "1777629600000", "1e30")]);
        let sessions = sqlite_sessions(&conn, "/work/app", "FALLBACK").unwrap();
        // `1e30` is not a date: the other column decides, not u64::MAX.
        assert_eq!(sessions[0].last_modified, "2026-05-01T10:00:00.000Z");

        let conn = conn_with(&[("/work/app", "c1", NEEDLE_VALUE, "1e30", "1e30")]);
        let sessions = sqlite_sessions(&conn, "/work/app", "FALLBACK").unwrap();
        assert_eq!(sessions[0].last_modified, "FALLBACK");
        assert_eq!(
            scan_conn(&conn, "FALLBACK").unwrap()[0].last_modified,
            "FALLBACK"
        );
    }

    #[test]
    fn project_and_session_times_are_ordered_by_parsed_times() {
        // SQLite orders a text time after a number; the newer one is the number.
        let conn = conn_with(&[
            (
                "/work/app",
                "older-text",
                NEEDLE_VALUE,
                "1",
                "2026-05-01T10:00:00Z",
            ),
            (
                "/work/app",
                "newer-number",
                NEEDLE_VALUE,
                "1",
                "1777629900000",
            ),
        ]);
        let projects = scan_conn(&conn, "").unwrap();
        assert_eq!(projects[0].last_modified, "2026-05-01T10:05:00.000Z");
        assert_eq!(projects[0].session_count, 2);
        let sessions = sessions_all(Some(&conn), None, "/work/app", "").unwrap();
        let ids: Vec<_> = sessions
            .iter()
            .map(|s| s.actual_session_id.as_str())
            .collect();
        assert_eq!(ids, ["newer-number", "older-text"]);
    }

    #[test]
    fn file_stores_serve_when_the_classic_query_fails() {
        let broken = Connection::open_in_memory().unwrap();
        broken.execute_batch("CREATE TABLE unrelated (x);").unwrap();
        let home = kiro_home_fixture();

        let projects = scan_all(Some(&broken), Some(home.path()), "").unwrap();
        assert_eq!(projects.len(), 2);
        let sessions = sessions_all(Some(&broken), Some(home.path()), "/work/app", "").unwrap();
        assert_eq!(sessions.len(), 2);
        let hits = search_all(
            Some(&broken),
            Some(home.path()),
            "needle",
            10,
            "",
            &SearchFilters::unrestricted(),
        )
        .unwrap();
        assert!(!hits.is_empty());

        // With no file store to serve the request, the Classic error stands.
        let empty = tempfile::tempdir().unwrap();
        for home in [Some(empty.path()), None] {
            assert!(scan_all(Some(&broken), home, "").is_err());
            assert!(sessions_all(Some(&broken), home, "/work/app", "").is_err());
            assert!(search_all(
                Some(&broken),
                home,
                "needle",
                10,
                "",
                &SearchFilters::unrestricted()
            )
            .is_err());
        }
    }

    #[test]
    fn a_folder_spelled_two_ways_is_one_project_for_scan_list_and_search() {
        let home = kiro_home_fixture();
        // `/work/app/` is the newer spelling, so it is the one that is kept.
        let conn = conn_with(&[
            ("/work/app", "c1", NEEDLE_VALUE, "1", "1777629600000"),
            ("/work/app/", "c2", NEEDLE_VALUE, "1", "1777629900000"),
        ]);

        let projects = scan_all(Some(&conn), Some(home.path()), "").unwrap();
        let count = |key: &str| {
            projects
                .iter()
                .find(|p| p.actual_path == key)
                .unwrap()
                .session_count
        };
        assert_eq!(count("/work/app/"), 3);
        assert_eq!(count("/work/app"), 1);

        let listed = |key: &str| -> Vec<String> {
            sessions_all(Some(&conn), Some(home.path()), key, "")
                .unwrap()
                .into_iter()
                .map(|s| s.session_id)
                .collect()
        };
        assert_eq!(listed("/work/app/").len(), 3);
        assert_eq!(listed("/work/app"), ["kiro://c1"]);

        let hits = search_all(
            Some(&conn),
            Some(home.path()),
            "needle",
            50,
            "",
            &SearchFilters::unrestricted(),
        )
        .unwrap();
        for hit in hits
            .iter()
            .filter(|m| m.session_id == "cli-1" || m.session_id == "sess-uuid-1")
        {
            assert_eq!(hit.project_path.as_deref(), Some("kiro:///work/app/"));
        }
    }

    #[test]
    fn cli_tool_results_in_the_text_and_results_shape_keep_their_text() {
        let tmp = tempfile::tempdir().unwrap();
        let events = [
            r#"{"version":"1","kind":"Prompt","data":{"message_id":"m1","content":[{"kind":"text","data":"hello"}],"meta":{"timestamp":1700000000}}}"#,
            r#"{"version":"1","kind":"AssistantMessage","data":{"message_id":"m2","content":[{"kind":"text","data":"Reading"},{"kind":"toolUse","data":{"toolUseId":"t1","name":"read","input":{}}}]}}"#,
            r#"{"version":"1","kind":"ToolResults","data":{"message_id":"m3","content":[{"kind":"text","data":"file contents here"}],"results":{"t1":{"output":"ok"}}}}"#,
            r#"{"version":"1","kind":"AssistantMessage","data":{"message_id":"m4","content":[{"kind":"toolUse","data":{"toolUseId":"a","name":"read","input":{}}},{"kind":"toolUse","data":{"toolUseId":"b","name":"read","input":{}}}]}}"#,
            r#"{"version":"1","kind":"ToolResults","data":{"message_id":"m5","content":[{"kind":"text","data":"which call?"}]}}"#,
            r#"{"version":"1","kind":"AssistantMessage","data":{"message_id":"m6","content":[{"kind":"toolUse","data":{"toolUseId":"c","name":"read","input":{}}}]}}"#,
            r#"{"version":"1","kind":"ToolResults","data":{"message_id":"m7","content":[{"kind":"text","data":"only unanswered"}]}}"#,
        ];
        write(
            &tmp.path().join("sessions/cli/fixture.jsonl"),
            &events.join("\n"),
        );

        let messages = kiro_files::load_messages(tmp.path(), "cli/fixture").unwrap();
        let result = |i: usize| &blocks(&messages[i])[0];
        // One result map key names the call.
        assert_eq!(result(2)["content"], "file contents here");
        assert_eq!(result(2)["tool_use_id"], "t1");
        // Two calls open and no key: the text is kept, tied to none.
        assert_eq!(result(4)["content"], "which call?");
        assert_eq!(result(4)["tool_use_id"], "");
        // `a` and `b` are still unanswered, so `c` is not the only open call.
        assert_eq!(result(6)["content"], "only unanswered");
        assert_eq!(result(6)["tool_use_id"], "");
        // Exactly one call unanswered: that one.
        let single = [
            r#"{"version":"1","kind":"AssistantMessage","data":{"message_id":"s1","content":[{"kind":"toolUse","data":{"toolUseId":"x","name":"read","input":{}}}]}}"#,
            r#"{"version":"1","kind":"ToolResults","data":{"message_id":"s2","content":[{"kind":"text","data":"x output"}]}}"#,
        ];
        write(
            &tmp.path().join("sessions/cli/single.jsonl"),
            &single.join("\n"),
        );
        let messages = kiro_files::load_messages(tmp.path(), "cli/single").unwrap();
        assert_eq!(blocks(&messages[1])[0]["tool_use_id"], "x");
        // Searchable like any other tool result.
        let hits = search_all(
            None,
            Some(tmp.path()),
            "file contents",
            5,
            "",
            &SearchFilters::unrestricted(),
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_session_below_a_linked_folder_is_never_loaded() {
        let home = kiro_home_fixture();
        let sessions = home.path().join("sessions");
        std::os::unix::fs::symlink(sessions.join("ws1"), sessions.join("alias")).unwrap();
        assert!(kiro_files::load_messages(home.path(), "sess/ws1/sess_one").is_ok());
        assert!(kiro_files::load_messages(home.path(), "sess/alias/sess_one").is_err());

        // A linked `cli` folder.
        let linked = tempfile::tempdir().unwrap();
        write(
            &linked.path().join("sessions/real/x.jsonl"),
            r#"{"version":"v1","kind":"Prompt","data":{"content":[{"kind":"text","data":"hi"}]}}"#,
        );
        std::os::unix::fs::symlink(
            linked.path().join("sessions/real"),
            linked.path().join("sessions/cli"),
        )
        .unwrap();
        assert!(kiro_files::load_messages(linked.path(), "cli/x").is_err());
        assert!(kiro_files::list_sessions(linked.path())
            .iter()
            .all(|s| s.locator != "cli/x"));
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_workspace_folder_does_not_hide_the_readable_sessions() {
        use std::os::unix::fs::PermissionsExt;
        let home = kiro_home_fixture();
        let locked = home.path().join("sessions/ws2");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let locators: Vec<_> = kiro_files::list_sessions(home.path())
            .into_iter()
            .map(|s| s.locator)
            .collect();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(locators.contains(&"cli/cli-1".to_string()), "{locators:?}");
        assert!(
            locators.contains(&"sess/ws1/sess_one".to_string()),
            "{locators:?}"
        );
    }

    #[test]
    fn every_key_of_a_text_result_closes_its_call() {
        let tmp = tempfile::tempdir().unwrap();
        let events = [
            r#"{"version":"1","kind":"AssistantMessage","data":{"message_id":"m1","content":[{"kind":"toolUse","data":{"toolUseId":"a","name":"read","input":{}}},{"kind":"toolUse","data":{"toolUseId":"b","name":"read","input":{}}}]}}"#,
            // Two keys: the text is tied to neither, but both calls are answered.
            r#"{"version":"1","kind":"ToolResults","data":{"message_id":"m2","content":[{"kind":"text","data":"both"}],"results":{"a":{},"b":{}}}}"#,
            r#"{"version":"1","kind":"AssistantMessage","data":{"message_id":"m3","content":[{"kind":"toolUse","data":{"toolUseId":"c","name":"read","input":{}}}]}}"#,
            r#"{"version":"1","kind":"ToolResults","data":{"message_id":"m4","content":[{"kind":"text","data":"only c is open"}]}}"#,
        ];
        write(
            &tmp.path().join("sessions/cli/multi.jsonl"),
            &events.join("\n"),
        );
        let messages = kiro_files::load_messages(tmp.path(), "cli/multi").unwrap();
        assert_eq!(blocks(&messages[1])[0]["tool_use_id"], "");
        assert_eq!(blocks(&messages[1])[0]["content"], "both");
        assert_eq!(blocks(&messages[3])[0]["tool_use_id"], "c");
    }

    #[test]
    fn projects_are_ordered_by_the_time_they_show_fallback_included() {
        let conn = conn_with(&[
            (
                "/work/dated",
                "c1",
                NEEDLE_VALUE,
                "1",
                "2026-05-01T10:00:00Z",
            ),
            ("/work/undated", "c2", NEEDLE_VALUE, "1", "not a time"),
        ]);
        // The undated project shows the (newer) fallback, so it comes first.
        let projects = scan_conn(&conn, "2026-06-01T00:00:00.000Z").unwrap();
        let order: Vec<_> = projects.iter().map(|p| p.actual_path.as_str()).collect();
        assert_eq!(order, ["/work/undated", "/work/dated"]);
        // An older fallback puts it last.
        let projects = scan_conn(&conn, "2026-01-01T00:00:00.000Z").unwrap();
        let order: Vec<_> = projects.iter().map(|p| p.actual_path.as_str()).collect();
        assert_eq!(order, ["/work/dated", "/work/undated"]);
    }
}
