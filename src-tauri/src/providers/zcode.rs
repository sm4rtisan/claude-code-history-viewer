//! Z Code provider (Z.ai's GLM-powered coding agent, <https://zcode.z.ai>).
//!
//! Z Code keeps the authoritative transcript history in a single SQLite store
//! at `<home>/.zcode/cli/db/db.sqlite` (WAL). Relevant tables:
//! - `session(id, directory, title, title_source, task_type, parent_id,
//!   time_created, time_updated, time_archived[, time_deleted])` — `directory` is the session
//!   cwd, `title` a generated/first-input title, epoch-ms timestamps.
//! - `message(id, session_id, sequence, time_created, data)` — `data` JSON:
//!   `{role, time:{created,completed}, parentID, modelId, tokens:{...},
//!   finish}`. Z Code writes the assistant model as camelCase `modelId`
//!   (only `parentID` keeps the opencode-style capital D); older databases
//!   still carry `modelID`, so both spellings are accepted.
//! - `part(id, message_id, session_id, sequence, data)` — content blocks in
//!   order: `{type:"text"|"reasoning"|"tool"|"file"|"timeline"|"step-start"|
//!   "step-finish", ...}`. A `tool` part merges the call and its result:
//!   `{callID, tool, state:{status, input, output}}`.
//!
//! We map parts to the viewer's Claude-style content blocks; merged tool
//! call/results are split into a `tool_use` block on the assistant message
//! plus a synthesized user-lane `tool_result` message, mirroring how Claude
//! Code transcripts record them. Subagent sessions (`task_type =
//! 'subagent_child'`) are not listed as sessions of their own; for usage
//! accounting they are rolled into the session that spawned them as sidechain
//! messages (#577), so `billing_total` stats include them and
//! `conversation_only` does not.

use crate::commands::session::SearchFilters;
use crate::models::{ClaudeMessage, ClaudeProject, ClaudeSession, TokenUsage};
use crate::providers::opencode::ChildSession;
use crate::providers::scan_report::ScanReport;
use crate::providers::ProviderInfo;
use crate::utils::{build_provider_message, ms_to_iso, search_json_value_case_insensitive};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

const PROVIDER: &str = "zcode";
const SCHEME: &str = "zcode://";
/// Separator between the project directory and session id in a session path.
const SESSION_SEP: char = '#';
const SUMMARY_MAX_CHARS: usize = 80;

/// Base dir: `$ZCODE_HOME` (relative values resolve against the cwd) or
/// `~/.zcode` — the same override convention as `CODEX_HOME`/`GEMINI_HOME`.
fn runtime_base() -> Option<PathBuf> {
    if let Ok(env_val) = std::env::var("ZCODE_HOME") {
        let path = PathBuf::from(&env_val);
        return Some(if path.is_absolute() {
            path
        } else {
            std::env::current_dir().ok()?.join(path)
        });
    }
    Some(crate::utils::home_dir()?.join(".zcode"))
}

pub(super) fn db_path() -> Option<PathBuf> {
    db_path_reporting(&ScanReport::default())
}

/// [`db_path`], recording in `report` a directory on the way to the
/// database that may not be looked into.
fn db_path_reporting(report: &ScanReport) -> Option<PathBuf> {
    let path = runtime_base()?.join("cli").join("db").join("db.sqlite");
    report.is_file(&path).then_some(path)
}

/// Open the store read-only (WAL readers are fine alongside a live writer).
fn open_db(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("Failed to open Z Code db: {e}"))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("Failed to set Z Code db busy timeout: {e}"))?;
    Ok(conn)
}

/// The database for a scan that records what it cannot read: `None` when
/// there is none, or when it is there but cannot be opened (recorded).
fn open_db_reporting(report: &ScanReport) -> Option<(PathBuf, Connection)> {
    let path = db_path_reporting(report)?;
    let conn = report.db(
        &path,
        Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY),
    )?;
    report.db(&path, conn.busy_timeout(Duration::from_secs(5)))?;
    Some((path, conn))
}

/// Detect a Z Code installation.
pub fn detect() -> Option<ProviderInfo> {
    let base = runtime_base()?;
    let db = db_path()?;
    Some(ProviderInfo {
        id: PROVIDER.to_string(),
        display_name: "Z Code".to_string(),
        base_path: base.to_string_lossy().to_string(),
        is_available: db.is_file(),
    })
}

/// Watched root (the db directory, so WAL checkpoints trigger refreshes).
pub fn get_base_path() -> Option<String> {
    db_path()?.parent().map(|p| p.to_string_lossy().to_string())
}

/// Scan Z Code projects (sessions grouped by their `directory` cwd).
pub fn scan_projects() -> Result<Vec<ClaudeProject>, String> {
    let Some(path) = db_path() else {
        return Ok(vec![]);
    };
    let conn = open_db(&path)?;
    scan_projects_conn(&conn)
}

/// [`scan_projects`], recording in `report` a database, or a row of it,
/// that cannot be read. Unlike [`scan_projects`], a database that cannot be
/// opened is no projects, not an error: for a caller that counts the report
/// only.
pub(crate) fn scan_projects_reporting(report: &ScanReport) -> Result<Vec<ClaudeProject>, String> {
    match open_db_reporting(report) {
        Some((path, conn)) => scan_projects_conn_reporting(&conn, &path, report),
        None => Ok(vec![]),
    }
}

/// Project identity for a session `directory` — shared by scan and search
/// so search hits group under the scanned project (#672).
fn project_path_for(directory: &str) -> String {
    format!("{SCHEME}{directory}")
}

/// Display name for a session `directory` (its leaf, else the directory).
fn project_name_for(directory: &str) -> String {
    Path::new(directory)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| directory.to_string())
}

/// The `ZCode` 0.18.4 `SqliteSessionStore` retains messages on soft delete.
/// Match `repositories/sessions.ts::listSessions` before counting or reading
/// any parts. Both migrations are optional in older databases. Only constant
/// SQL fragments are used below, never text from a database or a caller.
#[derive(Clone, Copy)]
struct SessionSchema {
    visible: &'static str,
    has_parent: bool,
    message_tie: &'static str,
}

impl SessionSchema {
    fn inspect(conn: &Connection) -> Result<Self, String> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('session') WHERE name = 'parent_id'),
                    EXISTS(SELECT 1 FROM pragma_table_info('session') WHERE name = 'time_deleted'),
                    EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'session_purge'),
                    EXISTS(SELECT 1 FROM pragma_table_list('message') WHERE wr = 1)",
            [],
            |row| {
                let deleted: bool = row.get(1)?;
                let purge: bool = row.get(2)?;
                let without_rowid: bool = row.get(3)?;
                let visible = match (deleted, purge) {
                    (false, false) => "session",
                    (true, false) => "(SELECT * FROM session WHERE time_deleted IS NULL)",
                    (false, true) => "(SELECT * FROM session WHERE NOT EXISTS \
                        (SELECT 1 FROM session_purge p WHERE p.session_id = session.id))",
                    (true, true) => "(SELECT * FROM session WHERE time_deleted IS NULL AND NOT EXISTS \
                        (SELECT 1 FROM session_purge p WHERE p.session_id = session.id))",
                };
                Ok(Self {
                    visible,
                    has_parent: row.get(0)?,
                    message_tie: if without_rowid { "m.id" } else { "m.rowid" },
                })
            },
        ).map_err(|e| e.to_string())
    }
}

/// Projects (one row per session `directory`) with session/message counts.
fn scan_projects_conn(conn: &Connection) -> Result<Vec<ClaudeProject>, String> {
    scan_projects_conn_reporting(conn, Path::new(""), &ScanReport::default())
}

fn scan_projects_conn_reporting(
    conn: &Connection,
    db: &Path,
    report: &ScanReport,
) -> Result<Vec<ClaudeProject>, String> {
    // One row per directory already: GROUP BY aggregates the counts and
    // `WHERE s.m_cnt > 0` keeps only sessions that would appear when loaded.
    let sessions = SessionSchema::inspect(conn)?.visible;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT s.directory, COUNT(*), SUM(m_cnt), MAX(s.time_updated) FROM ( \
                SELECT s.directory AS directory, s.time_updated AS time_updated, \
                       (SELECT COUNT(*) FROM message m WHERE m.session_id = s.id) AS m_cnt \
                FROM {sessions} s \
                WHERE (s.task_type IS NULL OR s.task_type != 'subagent_child') \
                  AND (s.time_archived IS NULL OR s.time_archived = 0) \
             ) s WHERE s.m_cnt > 0 GROUP BY s.directory"
        ))
        .map_err(|e| e.to_string())?;
    let mut projects: Vec<ClaudeProject> = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .filter_map(|row| report.db(db, row))
        .map(|(dir, sessions, messages, updated)| {
            let name = project_name_for(&dir);
            ClaudeProject {
                name,
                path: project_path_for(&dir),
                actual_path: dir,
                session_count: sessions.max(0) as usize,
                message_count: messages.unwrap_or(0).max(0) as usize,
                last_modified: ms_to_iso(updated.unwrap_or(0).max(0) as u64),
                git_info: None,
                provider: Some(PROVIDER.to_string()),
                storage_type: Some("sqlite".to_string()),
                custom_directory_label: None,
            }
        })
        .collect();
    projects.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
    Ok(projects)
}

/// Load the sessions for one Z Code project (`zcode://<directory>`).
pub fn load_sessions(
    project_path: &str,
    _exclude_sidechain: bool,
) -> Result<Vec<ClaudeSession>, String> {
    let Some(path) = db_path() else {
        return Ok(vec![]);
    };
    let directory = project_path.strip_prefix(SCHEME).unwrap_or(project_path);
    let report = ScanReport::default();
    super::summary_cache::try_read(
        PROVIDER,
        Path::new(project_path),
        || {
            if !report.is_empty() {
                return None;
            }
            super::message_source::Version::database(path.clone())
        },
        || load_sessions_conn_reporting(&open_db(&path)?, directory, &path, &report),
    )
}

/// [`load_sessions`], recording in `report` a database, or a row of it,
/// that cannot be read. Unlike [`load_sessions`], a database that cannot be
/// opened is no sessions, not an error: for a caller that counts the report
/// only.
pub(crate) fn load_sessions_reporting(
    project_path: &str,
    report: &ScanReport,
) -> Result<Vec<ClaudeSession>, String> {
    let directory = project_path.strip_prefix(SCHEME).unwrap_or(project_path);
    match open_db_reporting(report) {
        Some((path, conn)) => load_sessions_conn_reporting(&conn, directory, &path, report),
        None => Ok(vec![]),
    }
}

/// Sessions of one Z Code project (`directory`), newest first.
#[cfg(test)]
fn load_sessions_conn(conn: &Connection, directory: &str) -> Result<Vec<ClaudeSession>, String> {
    load_sessions_conn_reporting(conn, directory, Path::new(""), &ScanReport::default())
}

fn load_sessions_conn_reporting(
    conn: &Connection,
    directory: &str,
    db: &Path,
    report: &ScanReport,
) -> Result<Vec<ClaudeSession>, String> {
    let sessions = SessionSchema::inspect(conn)?.visible;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT s.id, s.title, s.title_source, s.time_created, s.time_updated, \
                    (SELECT COUNT(*) FROM message m WHERE m.session_id = s.id) AS msg_cnt, \
                    EXISTS(SELECT 1 FROM part p WHERE p.session_id = s.id \
                           AND json_extract(p.data, '$.type') = 'tool') AS has_tool \
             FROM {sessions} s \
             WHERE s.directory = ?1 \
               AND (s.task_type IS NULL OR s.task_type != 'subagent_child') \
               AND (s.time_archived IS NULL OR s.time_archived = 0)"
        ))
        .map_err(|e| e.to_string())?;
    let project_name = Path::new(directory)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    let sessions = stmt
        .query_map([directory], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .filter_map(|row| report.db(db, row))
        .filter(|(_, _, _, _, _, msg_cnt, _)| *msg_cnt > 0)
        .map(
            |(id, title, title_source, created, updated, msg_cnt, has_tool)| {
                let created_iso = ms_to_iso(created.max(0) as u64);
                let updated_iso = ms_to_iso(updated.max(0) as u64);
                let summary = title
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(summarize);
                ClaudeSession {
                    session_id: format!("{SCHEME}{directory}{SESSION_SEP}{id}"),
                    actual_session_id: id.clone(),
                    file_path: format!("{SCHEME}{directory}{SESSION_SEP}{id}"),
                    project_name: project_name.clone(),
                    message_count: msg_cnt.max(0) as usize,
                    first_message_time: created_iso.clone(),
                    last_message_time: updated_iso.clone(),
                    last_modified: updated_iso,
                    has_tool_use: has_tool != 0,
                    has_errors: false,
                    summary,
                    is_renamed: title_source.as_deref() == Some("custom"),
                    provider: Some(PROVIDER.to_string()),
                    storage_type: Some("sqlite".to_string()),
                    entrypoint: None,
                }
            },
        )
        .collect();
    Ok(sessions)
}

/// Load all messages from one Z Code session (`zcode://<directory>#<session_id>`).
pub fn load_messages(session_path: &str) -> Result<Vec<ClaudeMessage>, String> {
    let Some(path) = db_path() else {
        return Err("Z Code db not found".to_string());
    };
    let (_, session_id) = parse_session_path(session_path)?;
    let conn = open_db(&path)?;
    load_messages_conn(&conn, &session_id)
}

/// A session's messages plus those of every subagent run it spawned
/// (recursively), for usage accounting only — the viewer keeps using
/// [`load_messages`]. Descendant messages are marked `is_sidechain`, so the
/// stats mode filter counts them under `billing_total` and drops them under
/// `conversation_only`, as it does for Claude subagents (#577).
pub fn load_messages_with_subagents(session_path: &str) -> Result<Vec<ClaudeMessage>, String> {
    let Some(path) = db_path() else {
        return Err("Z Code db not found".to_string());
    };
    let (_, session_id) = parse_session_path(session_path)?;
    let conn = open_db(&path)?;
    load_messages_with_subagents_conn(&conn, &session_id)
}

fn load_messages_with_subagents_conn(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<ClaudeMessage>, String> {
    let schema = SessionSchema::inspect(conn)?;
    let mut messages = read_messages(conn, session_id, schema)?;
    for child_id in descendant_subagent_ids(conn, session_id, schema)? {
        let mut child = read_messages(conn, &child_id, schema)?;
        for message in &mut child {
            message.is_sidechain = Some(true);
        }
        messages.extend(child);
    }
    Ok(messages)
}

/// Ids of the `subagent_child` sessions below `session_id`, at any depth.
/// Other rows that point at the session via `parent_id` are listed as
/// sessions of their own and are left out so they are not counted twice.
/// `UNION` (not `UNION ALL`) keeps a corrupted `parent_id` cycle finite, and
/// the session itself is excluded even when it sits on such a cycle. A store
/// without the `parent_id` column has nothing to roll up; any other failure
/// is returned rather than silently under-counting.
fn descendant_subagent_ids(
    conn: &Connection,
    session_id: &str,
    schema: SessionSchema,
) -> Result<Vec<String>, String> {
    if !schema.has_parent {
        return Ok(Vec::new());
    }
    let sessions = schema.visible;
    let mut stmt = conn
        .prepare(&format!(
            "WITH RECURSIVE descendants(id) AS ( \
                 SELECT id FROM {sessions} WHERE id = ?1 \
                 UNION \
                 SELECT s.id FROM {sessions} s JOIN descendants d ON s.parent_id = d.id \
                  WHERE s.task_type = 'subagent_child' \
             ) SELECT id FROM descendants WHERE id != ?1"
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([session_id], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

/// The subagent runs `session_path` (`zcode://<directory>#<session_id>`)
/// spawned directly: `subagent_child` rows whose `parent_id` is the session,
/// oldest first. Z Code keeps them in its database rather than as sidechain
/// files, so the `SubAgent` panel reads them from there, as it does for
/// `OpenCode` (#761). A deeper run is listed by its own parent. Empty when
/// there is no store or it predates `parent_id`; a failing query is an error.
pub fn load_child_sessions(session_path: &str) -> Result<Vec<ChildSession>, String> {
    let (_, session_id) = parse_session_path(session_path)?;
    let Some(path) = db_path() else {
        return Ok(Vec::new());
    };
    let conn = open_db(&path)?;
    load_child_sessions_conn(&conn, &session_id)
}

fn load_child_sessions_conn(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<ChildSession>, String> {
    let schema = SessionSchema::inspect(conn)?;
    if !schema.has_parent {
        return Ok(Vec::new());
    }
    // Counted like the session list counts a session's messages.
    let sessions = schema.visible;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT s.id, s.title, s.time_created, s.time_updated, \
                    (SELECT COUNT(*) FROM message m WHERE m.session_id = s.id) \
             FROM {sessions} s \
             WHERE s.parent_id = ?1 AND s.task_type = 'subagent_child' AND s.id != ?1 \
               AND EXISTS (SELECT 1 FROM {sessions} WHERE id = ?1) \
             ORDER BY s.time_created, s.id"
        ))
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([session_id], |row| {
            Ok(ChildSession {
                id: row.get(0)?,
                title: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                created_at: ms_to_iso(row.get::<_, i64>(2)?.max(0) as u64),
                updated_at: ms_to_iso(row.get::<_, i64>(3)?.max(0) as u64),
                message_count: row.get::<_, i64>(4)?.max(0) as usize,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

/// Split `zcode://<directory>#<session_id>` into its two parts.
fn parse_session_path(session_path: &str) -> Result<(String, String), String> {
    let stripped = session_path.strip_prefix(SCHEME).unwrap_or(session_path);
    stripped
        .rsplit_once(SESSION_SEP)
        .map(|(dir, id)| (dir.to_string(), id.to_string()))
        .ok_or_else(|| format!("Invalid Z Code session path: {session_path}"))
}

/// Every viewer-visible message of one session, in `sequence` order.
fn load_messages_conn(conn: &Connection, session_id: &str) -> Result<Vec<ClaudeMessage>, String> {
    read_messages(conn, session_id, SessionSchema::inspect(conn)?)
}

fn read_messages(
    conn: &Connection,
    session_id: &str,
    schema: SessionSchema,
) -> Result<Vec<ClaudeMessage>, String> {
    // The viewer omits messages with no visible parts. An ordered inner
    // join gives us one snapshot and only the current message to buffer.
    // The writer keeps legacy NULL sequences last. Equal message times use
    // insertion order, unlike part ties which use the part id.
    // Older stores can have readable messages without a session header.
    // Check membership only where ZCode tracks deletion state.
    let visibility = if schema.visible == "session" {
        String::new()
    } else {
        format!(
            " AND EXISTS (SELECT 1 FROM {} WHERE id = ?1)",
            schema.visible
        )
    };
    let message_tie = schema.message_tie;
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT m.id, m.time_created, m.data, p.data \
             FROM message AS m JOIN part AS p ON p.message_id = m.id AND p.session_id = m.session_id \
             WHERE m.session_id = ?1{visibility} \
             ORDER BY m.sequence IS NULL, m.sequence, m.time_created, {message_tie}, \
                      p.sequence IS NULL, p.sequence, p.time_created, p.id"
        ))
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query([session_id]).map_err(|e| e.to_string())?;
    let mut messages = Vec::new();
    let mut current: Option<(String, i64, Value)> = None;
    let mut parts = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let text = |col: usize| row.get_ref(col).ok()?.as_str().ok();
        let json = |col| serde_json::from_str::<Value>(text(col)?).ok();
        let Some(id) = text(0) else {
            continue;
        };
        if current.as_ref().is_none_or(|(prev, _, _)| prev != id) {
            if let Some((prev, created, data)) = current.take() {
                append_message(&mut messages, session_id, &prev, created, &data, &parts);
                parts.clear();
            }
            let (Ok(created), Some(data)) = (row.get(1), json(2)) else {
                continue;
            };
            current = Some((id.to_owned(), created, data));
        }
        if let Some(part) = json(3) {
            parts.push(part);
        }
    }
    if let Some((id, created, data)) = current {
        append_message(&mut messages, session_id, &id, created, &data, &parts);
    }
    Ok(messages)
}

/// Convert one DB message (plus its parts) into viewer messages, appending a
/// synthesized user-lane `tool_result` message when tool parts are present.
fn append_message(
    out: &mut Vec<ClaudeMessage>,
    session_id: &str,
    msg_id: &str,
    created_ms: i64,
    rec: &Value,
    parts: &[Value],
) {
    let role = rec.get("role").and_then(Value::as_str).unwrap_or("user");
    if !matches!(role, "user" | "assistant") {
        return;
    }
    let timestamp = rec
        .pointer("/time/created")
        .and_then(Value::as_i64)
        .map(|ms| ms_to_iso(ms.max(0) as u64))
        .unwrap_or_else(|| ms_to_iso(created_ms.max(0) as u64));

    let mut blocks: Vec<Value> = Vec::new();
    let mut tool_results: Vec<Value> = Vec::new();
    for part in parts {
        match part.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        blocks.push(json!({ "type": "text", "text": text }));
                    }
                }
            }
            "reasoning" => {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        blocks
                            .push(json!({ "type": "thinking", "thinking": text, "signature": "" }));
                    }
                }
            }
            "tool" => {
                let call_id = part.get("callID").and_then(Value::as_str).unwrap_or("");
                let name = part
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let state = part.get("state").cloned().unwrap_or_else(|| json!({}));
                let input = state.get("input").cloned().unwrap_or_else(|| json!({}));
                blocks.push(json!({
                    "type": "tool_use", "id": call_id, "name": name, "input": input
                }));
                let status = state.get("status").and_then(Value::as_str).unwrap_or("");
                let output = state.get("output").map(stringify_value).unwrap_or_default();
                tool_results.push(json!({
                    "type": "tool_result",
                    "tool_use_id": call_id,
                    "content": output,
                    "is_error": status == "failed" || status == "error",
                    "is_error_source": "derived",
                }));
            }
            // step-start / step-finish are agent-loop step markers, timeline is
            // a UI event, file is an attachment behind a zcode-artifact:// URL
            // the viewer cannot resolve — all skipped.
            _ => {}
        }
    }
    if blocks.is_empty() && tool_results.is_empty() {
        return;
    }

    // Z Code stores the assistant model as camelCase `modelId` — only
    // `parentID` keeps the opencode-style capital D. Older databases, and rows
    // the model-selection migration never rewrote, still carry `modelID`, so
    // accept both spellings and prefer the current one.
    let model = rec
        .get("modelId")
        .or_else(|| rec.get("modelID"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut msg = build_provider_message(
        PROVIDER,
        msg_id.to_string(),
        session_id,
        timestamp,
        role,
        Some(role),
        Some(Value::Array(blocks)),
        model,
    );
    msg.parent_uuid = rec
        .get("parentID")
        .and_then(Value::as_str)
        .map(str::to_string);
    if role == "assistant" {
        if let Some(tokens) = rec.get("tokens") {
            msg.usage = Some(convert_usage(tokens));
        }
        if let Some(finish) = rec.get("finish").and_then(Value::as_str) {
            msg.stop_reason = Some(match finish {
                "tool-calls" => "tool_use".to_string(),
                "stop" => "end_turn".to_string(),
                other => other.to_string(),
            });
        }
        if let Some(completed) = rec.pointer("/time/completed").and_then(Value::as_i64) {
            let started = rec
                .pointer("/time/created")
                .and_then(Value::as_i64)
                .unwrap_or(completed);
            msg.duration_ms = Some((completed - started).max(0) as u64);
        }
    }
    out.push(msg);

    if !tool_results.is_empty() {
        let done_at = rec
            .pointer("/time/completed")
            .and_then(Value::as_i64)
            .unwrap_or(created_ms);
        let mut result_msg = build_provider_message(
            PROVIDER,
            format!("{msg_id}-results"),
            session_id,
            ms_to_iso(done_at.max(0) as u64),
            "user",
            Some("user"),
            Some(Value::Array(tool_results)),
            None,
        );
        result_msg.parent_uuid = Some(msg_id.to_string());
        out.push(result_msg);
    }
}

/// `ZCode` CLI 0.18.4 preserves provider totals in `toTokenUsageInfo`.
/// Omnilogue adds five disjoint categories. Only split out both subsets
/// when the recorded total confirms input + output already covers them.
fn convert_usage(tokens: &Value) -> TokenUsage {
    let count = |v: &Value| v.as_i64().map(|n| n.clamp(0, i64::from(u32::MAX)) as u32);
    let input = tokens.get("input").and_then(count);
    let output = tokens.get("output").and_then(count);
    let reasoning = tokens.get("reasoning").and_then(count);
    let cached = tokens.pointer("/cache/read").and_then(count);
    let created = tokens.pointer("/cache/write").and_then(count);
    let inclusive = input.zip(output).is_some_and(|(i, o)| {
        tokens.get("total").and_then(Value::as_u64) == Some(u64::from(i) + u64::from(o))
    });
    // Older rows without an authoritative total treated only cache reads
    // as part of input, with reasoning and cache creation already separate.
    let uncached = input.unwrap_or(0).saturating_sub(cached.unwrap_or(0));
    TokenUsage {
        input_tokens: Some(if inclusive {
            uncached.saturating_sub(created.unwrap_or(0))
        } else {
            uncached
        }),
        output_tokens: if inclusive {
            output.map(|n| n.saturating_sub(reasoning.unwrap_or(0)))
        } else {
            output
        },
        cache_creation_input_tokens: created,
        cache_read_input_tokens: cached,
        reasoning_tokens: reasoning,
        service_tier: None,
        ..Default::default()
    }
}

fn stringify_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Collapse whitespace and clip to the summary length with an ellipsis.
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

/// Search across all Z Code sessions.
pub fn search(query: &str, limit: usize) -> Result<Vec<ClaudeMessage>, String> {
    search_with_filters(query, limit, &SearchFilters::unrestricted())
}

pub(crate) fn search_with_filters(
    query: &str,
    limit: usize,
    filters: &SearchFilters<'_>,
) -> Result<Vec<ClaudeMessage>, String> {
    let Some(path) = db_path() else {
        return Ok(vec![]);
    };
    if query.is_empty() || limit == 0 {
        return Ok(vec![]);
    }
    let conn = open_db(&path)?;
    search_conn(&conn, query, limit, filters)
}

/// Candidate-session filter pushed into SQL. Only applied when the query is
/// safe for a `LIKE` prefilter: SQLite's `LIKE` is case-insensitive for ASCII
/// only, and raw `part.data` is JSON — a query containing `"`/`\`/control
/// characters can be contiguous in parsed text but escaped in the raw column,
/// so those queries (and non-ASCII ones) fall back to scanning every session
/// and letting the Rust matcher decide, which cannot lose results.
fn like_prefilter_pattern(query: &str) -> Option<String> {
    let safe =
        query.is_ascii() && !query.contains(['"', '\\']) && !query.chars().any(char::is_control);
    safe.then(|| {
        let escaped: String = query
            .chars()
            .map(|c| match c {
                '\\' => "\\\\".to_string(),
                '%' => "\\%".to_string(),
                '_' => "\\_".to_string(),
                other => other.to_string(),
            })
            .collect();
        format!("%{escaped}%")
    })
}

/// Case-insensitive search over all sessions, `limit`-capped.
fn search_conn(
    conn: &Connection,
    query: &str,
    limit: usize,
    filters: &SearchFilters<'_>,
) -> Result<Vec<ClaudeMessage>, String> {
    let query_lower = query.to_lowercase();
    let mut results = Vec::new();

    // Narrow to candidate sessions before any JSON parsing: one indexed
    // EXISTS probe per session instead of loading every message and part.
    let pattern = like_prefilter_pattern(query);
    let schema = SessionSchema::inspect(conn)?;
    let sessions = schema.visible;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT id, directory FROM {sessions} s \
             WHERE (task_type IS NULL OR task_type != 'subagent_child') \
               AND (time_archived IS NULL OR time_archived = 0) \
               AND (?1 IS NULL OR EXISTS ( \
                    SELECT 1 FROM part p WHERE p.session_id = s.id \
                      AND p.data LIKE ?1 ESCAPE '\\'))"
        ))
        .map_err(|e| e.to_string())?;
    let sessions = stmt
        .query_map(rusqlite::params![pattern], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| e.to_string())?
        .flatten()
        .collect::<Vec<_>>();

    for (session_id, directory) in sessions {
        if results.len() >= limit {
            break;
        }
        let project_name = project_name_for(&directory);
        let project_path = project_path_for(&directory);
        if !filters.matches_project(Some(&project_path), Some(&project_name))
            || !filters.matches_session(&session_id)
        {
            continue;
        }
        for mut msg in read_messages(conn, &session_id, schema)? {
            if results.len() >= limit {
                break;
            }
            if !filters.matches_message(&msg) {
                continue;
            }
            let matched = msg
                .content
                .as_ref()
                .map(|c| search_json_value_case_insensitive(c, &query_lower))
                .unwrap_or(false);
            if matched {
                msg.project_name = Some(project_name.clone());
                msg.project_path = Some(project_path.clone());
                results.push(msg);
            }
        }
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Schema subset we read. `task_type` is deliberately nullable here even
    /// though the wild store declares it NOT NULL — the queries guard against
    /// NULL so a future schema change degrades gracefully instead of hiding
    /// sessions.
    const TEST_SCHEMA: &str = "CREATE TABLE session (
                id text primary key, project_id text not null, directory text not null,
                title text not null, task_type text default 'interactive',
                title_source text default 'first_input', parent_id text,
                time_created integer not null, time_updated integer not null,
                time_archived integer
            );
            CREATE TABLE message (
                id text primary key, session_id text not null,
                time_created integer not null, data text not null, sequence integer
            );
            CREATE TABLE part (
                id text primary key, message_id text not null, session_id text not null,
                time_created integer not null, data text not null, sequence integer
            );";

    /// Build an in-memory DB mirroring the Z Code schema subset we read.
    fn test_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(TEST_SCHEMA).unwrap();
        conn
    }

    /// Build a real file-backed store under `<temp>/cli/db/db.sqlite` and
    /// point `ZCODE_HOME` at `<temp>`, returning the temp dir (keep it alive
    /// for the duration of the test) and the connection to seed with.
    fn temp_zcode_home() -> (tempfile::TempDir, Connection, Option<String>) {
        let temp = tempfile::TempDir::new().unwrap();
        let db_dir = temp.path().join("cli").join("db");
        std::fs::create_dir_all(&db_dir).unwrap();
        let conn = Connection::open(db_dir.join("db.sqlite")).unwrap();
        conn.execute_batch(TEST_SCHEMA).unwrap();
        let original = set_zcode_home(temp.path());
        (temp, conn, original)
    }

    /// Save/restore pattern from the vibe provider tests: the suite runs with
    /// `--test-threads=1`, so mutating `ZCODE_HOME` is safe as long as every
    /// test restores the previous value.
    fn set_zcode_home(path: &std::path::Path) -> Option<String> {
        let original = std::env::var("ZCODE_HOME").ok();
        std::env::set_var("ZCODE_HOME", path);
        original
    }

    fn restore_zcode_home(original: Option<String>) {
        if let Some(value) = original {
            std::env::set_var("ZCODE_HOME", value);
        } else {
            std::env::remove_var("ZCODE_HOME");
        }
    }

    fn insert_session(conn: &Connection, id: &str, dir: &str, title: &str, task_type: &str) {
        conn.execute(
            "INSERT INTO session (id, project_id, directory, title, task_type, time_created, time_updated) \
             VALUES (?1, 'p', ?2, ?3, ?4, 1788599956241, 1788599999999)",
            rusqlite::params![id, dir, title, task_type],
        )
        .unwrap();
    }

    fn insert_message(conn: &Connection, id: &str, session: &str, seq: i64, data: &str) {
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, data, sequence) \
             VALUES (?1, ?2, 1788599956241, ?3, ?4)",
            rusqlite::params![id, session, data, seq],
        )
        .unwrap();
    }

    fn insert_part(conn: &Connection, id: &str, msg: &str, session: &str, seq: i64, data: &str) {
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, data, sequence) \
             VALUES (?1, ?2, ?3, 1788599956241, ?4, ?5)",
            rusqlite::params![id, msg, session, data, seq],
        )
        .unwrap();
    }

    fn seed(conn: &Connection) {
        insert_session(
            conn,
            "sess-1",
            "/Users/jack/proj",
            "fix the login bug",
            "interactive",
        );
        insert_session(
            conn,
            "sess-2",
            "/Users/jack/proj",
            "other session",
            "interactive",
        );
        insert_session(
            conn,
            "sess-sub",
            "/Users/jack/proj",
            "subagent",
            "subagent_child",
        );
        insert_message(
            conn,
            "m1",
            "sess-1",
            0,
            r#"{"role":"user","time":{"created":1788599956241}}"#,
        );
        insert_part(
            conn,
            "p1",
            "m1",
            "sess-1",
            0,
            r#"{"type":"text","text":"why does LOGIN fail?"}"#,
        );
        insert_message(
            conn,
            "m2",
            "sess-1",
            1,
            concat!(
                r#"{"role":"assistant","time":{"created":1788599956241,"completed":1788599961259},"#,
                r#""modelID":"GLM-5.3","finish":"tool-calls","#,
                r#""tokens":{"total":13085,"input":12858,"output":227,"reasoning":10,"cache":{"read":9984,"write":0}}}"#
            ),
        );
        insert_part(conn, "p2", "m2", "sess-1", 0, r#"{"type":"step-start"}"#);
        insert_part(
            conn,
            "p3",
            "m2",
            "sess-1",
            1,
            r#"{"type":"reasoning","text":"checking auth"}"#,
        );
        insert_part(
            conn,
            "p4",
            "m2",
            "sess-1",
            2,
            r#"{"type":"tool","callID":"call-1","tool":"Read","state":{"status":"completed","input":{"file_path":"/x/HANDOFF.md"},"output":"line1"}}"#,
        );
        insert_part(conn, "p5", "m2", "sess-1", 3, r#"{"type":"step-finish"}"#);
    }

    #[test]
    fn scan_groups_by_directory_and_skips_subagents() {
        let conn = test_db();
        seed(&conn);
        let projects = scan_projects_conn(&conn).unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].actual_path, "/Users/jack/proj");
        // sess-2 has no messages and is excluded from the count, matching
        // what load_sessions filters.
        assert_eq!(projects[0].session_count, 1);
        assert_eq!(projects[0].provider.as_deref(), Some("zcode"));
    }

    #[test]
    fn load_sessions_marks_tool_use_and_titles() {
        let conn = test_db();
        seed(&conn);
        let sessions = load_sessions_conn(&conn, "/Users/jack/proj").unwrap();
        // sess-2 has no messages and is filtered out.
        assert_eq!(sessions.len(), 1);
        let first = sessions
            .iter()
            .find(|s| s.actual_session_id == "sess-1")
            .unwrap();
        assert_eq!(first.summary.as_deref(), Some("fix the login bug"));
        assert!(first.has_tool_use);
        assert!(first
            .session_id
            .starts_with("zcode:///Users/jack/proj#sess-1"));
    }

    #[test]
    fn transcript_orders_parts_and_skips_unreadable_rows_between_messages() {
        let conn = test_db();
        for (id, seq) in [("late", 5), ("early", 1), ("empty", 2)] {
            insert_message(&conn, id, "s", seq, r#"{"role":"user"}"#);
        }
        insert_message(&conn, "bad", "s", 3, "bad JSON");
        insert_message(&conn, "foreign", "t", 0, r#"{"role":"user"}"#);
        for (id, msg, seq) in [
            ("last", "late", 0),
            ("second", "early", 2),
            ("first", "early", 2),
            ("start", "early", 0),
            ("ignored", "bad", 0),
            ("other", "foreign", 0),
        ] {
            let text = json!({"type":"text","text":id});
            insert_part(&conn, id, msg, "s", seq, &text.to_string());
        }
        insert_part(&conn, "broken", "early", "s", 1, "{");
        let msgs = load_messages_conn(&conn, "s").unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].uuid, "early");
        assert_eq!(
            msgs[0].content,
            Some(json!([
                {"type":"text","text":"start"},
                {"type":"text","text":"first"},
                {"type":"text","text":"second"}
            ]))
        );
        assert_eq!(msgs[1].uuid, "late");
        assert_eq!(msgs[1].content.as_ref().unwrap()[0]["text"], "last");
    }

    #[test]
    fn load_messages_splits_tool_call_and_result() {
        let conn = test_db();
        seed(&conn);
        let messages = load_messages_conn(&conn, "sess-1").unwrap();
        // user + assistant + synthesized tool_result lane
        assert_eq!(messages.len(), 3);

        assert_eq!(messages[0].role.as_deref(), Some("user"));
        let ub = messages[0].content.as_ref().unwrap().as_array().unwrap();
        assert_eq!(ub[0]["type"], "text");
        assert_eq!(ub[0]["text"], "why does LOGIN fail?");

        let a = &messages[1];
        assert_eq!(a.role.as_deref(), Some("assistant"));
        assert_eq!(a.model.as_deref(), Some("GLM-5.3"));
        assert_eq!(a.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(a.duration_ms, Some(5018));
        let usage = a.usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, Some(2874)); // 12858 - 9984 cached
        assert_eq!(usage.cache_read_input_tokens, Some(9984));
        let ab = a.content.as_ref().unwrap().as_array().unwrap();
        assert_eq!(ab[0]["type"], "thinking");
        assert_eq!(ab[1]["type"], "tool_use");
        assert_eq!(ab[1]["id"], "call-1");
        assert_eq!(ab[1]["name"], "Read");

        let r = &messages[2];
        assert_eq!(r.role.as_deref(), Some("user"));
        assert_eq!(r.parent_uuid.as_deref(), Some("m2"));
        let rb = r.content.as_ref().unwrap().as_array().unwrap();
        assert_eq!(rb[0]["type"], "tool_result");
        assert_eq!(rb[0]["tool_use_id"], "call-1");
        assert_eq!(rb[0]["content"], "line1");
        assert_eq!(rb[0]["is_error"], false);
    }

    #[test]
    fn load_messages_accepts_camelcase_model_field() {
        // Z Code writes the assistant model as camelCase `modelId` (only
        // `parentID` keeps the opencode-style capital D). The parser must
        // accept that spelling, otherwise `model` stays empty and the whole
        // message-details row — model name, token usage, cost, duration —
        // silently disappears from the viewer.
        let conn = test_db();
        seed(&conn);
        insert_message(
            &conn,
            "m8",
            "sess-1",
            2,
            concat!(
                r#"{"role":"assistant","time":{"created":1788599956241,"completed":1788599961259},"#,
                r#""parentID":"m2","modelId":"GLM-5.3-Flash","#,
                r#""tokens":{"input":32028,"output":1481,"reasoning":7,"cache":{"read":30000,"write":28}}}"#
            ),
        );
        insert_part(
            &conn,
            "p8",
            "m8",
            "sess-1",
            0,
            r#"{"type":"text","text":"done"}"#,
        );

        let messages = load_messages_conn(&conn, "sess-1").unwrap();
        let a = messages.iter().find(|m| m.uuid == "m8").unwrap();
        assert_eq!(a.model.as_deref(), Some("GLM-5.3-Flash"));
        assert_eq!(a.stop_reason.as_deref(), None);
        let usage = a.usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, Some(2028)); // 32028 - 30000 cached
        assert_eq!(usage.output_tokens, Some(1481));
        assert_eq!(usage.cache_read_input_tokens, Some(30000));
        assert_eq!(usage.cache_creation_input_tokens, Some(28));
        assert_eq!(usage.reasoning_tokens, Some(7));
    }

    #[test]
    fn load_messages_prefers_camelcase_model_field_over_legacy_spelling() {
        // Z Code's model-selection migration patches `modelId` into the stored
        // row without removing the legacy `modelID`, so both spellings can be
        // present at once. The current contract wins when they disagree.
        let conn = test_db();
        seed(&conn);
        insert_message(
            &conn,
            "m9",
            "sess-1",
            3,
            concat!(
                r#"{"role":"assistant","time":{"created":1788599956241},"#,
                r#""modelID":"legacy-name","modelId":"GLM-5.3-Flash","#,
                r#""tokens":{"input":10,"output":5,"reasoning":0,"cache":{"read":0,"write":0}}}"#
            ),
        );
        insert_part(
            &conn,
            "p9",
            "m9",
            "sess-1",
            0,
            r#"{"type":"text","text":"done"}"#,
        );

        let messages = load_messages_conn(&conn, "sess-1").unwrap();
        let a = messages.iter().find(|m| m.uuid == "m9").unwrap();
        assert_eq!(a.model.as_deref(), Some("GLM-5.3-Flash"));
    }

    #[test]
    fn search_prefilters_ascii_queries() {
        let conn = test_db();
        seed(&conn);
        // "login" matches the "why does LOGIN fail?" text case-insensitively
        // via the SQL prefilter plus the Rust matcher.
        let hits = search_conn(&conn, "login", 10, &SearchFilters::unrestricted()).unwrap();
        assert!(!hits.is_empty());
        assert!(hits.iter().all(|m| m.provider.as_deref() == Some("zcode")));
    }

    #[test]
    fn search_hits_carry_scanned_project_path_for_same_named_directories() {
        let conn = test_db();
        for (sid, dir) in [("sa", "/work/client-a/app"), ("sb", "/work/client-b/app")] {
            insert_session(&conn, sid, dir, "t", "interactive");
            let mid = format!("m-{sid}");
            insert_message(
                &conn,
                &mid,
                sid,
                0,
                r#"{"role":"user","time":{"created":1}}"#,
            );
            let text = format!(r#"{{"type":"text","text":"needle {sid}"}}"#);
            insert_part(&conn, &format!("p-{sid}"), &mid, sid, 0, &text);
        }

        let projects = scan_projects_conn(&conn).unwrap();
        let path_of = |dir: &str| {
            projects
                .iter()
                .find(|p| p.actual_path == dir)
                .map(|p| p.path.clone())
                .unwrap()
        };
        let a = path_of("/work/client-a/app");
        let b = path_of("/work/client-b/app");
        assert_ne!(a, b);

        let hits = search_conn(&conn, "needle", 10, &SearchFilters::unrestricted()).unwrap();
        assert_eq!(hits.len(), 2);
        for hit in &hits {
            let text = hit.content.as_ref().unwrap().to_string();
            let expected = if text.contains("needle sa") { &a } else { &b };
            assert_eq!(hit.project_path.as_ref(), Some(expected));
            assert_eq!(hit.project_name.as_deref(), Some("app"));
        }
    }

    #[test]
    fn search_falls_back_to_full_scan_for_non_ascii() {
        let conn = test_db();
        seed(&conn);
        insert_message(
            &conn,
            "m9",
            "sess-2",
            0,
            r#"{"role":"user","time":{"created":1788599956241}}"#,
        );
        insert_part(
            &conn,
            "p9",
            "m9",
            "sess-2",
            0,
            r#"{"type":"text","text":"查看登录问题"}"#,
        );
        // Non-ASCII bypasses the LIKE prefilter and still matches.
        let hits = search_conn(&conn, "登录", 10, &SearchFilters::unrestricted()).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, "sess-2");
    }

    #[test]
    fn like_pattern_escapes_metacharacters_and_guards_unsafe_queries() {
        // LIKE metacharacters are escaped so the prefilter stays literal.
        assert_eq!(
            like_prefilter_pattern("a%b_c"),
            Some("%a\\%b\\_c%".to_string())
        );
        // Non-ASCII, quotes, backslashes and control chars cannot be safely
        // matched against the raw JSON column — those queries bypass the
        // prefilter entirely.
        assert_eq!(like_prefilter_pattern("登录"), None);
        assert_eq!(like_prefilter_pattern("say \"hi\""), None);
        assert_eq!(like_prefilter_pattern("a\\b"), None);
        assert_eq!(like_prefilter_pattern("a\nb"), None);
    }

    #[test]
    fn search_treats_percent_as_literal() {
        let conn = test_db();
        seed(&conn);
        // No content anywhere contains a literal '%'.
        assert!(search_conn(&conn, "%", 10, &SearchFilters::unrestricted())
            .unwrap()
            .is_empty());
    }

    fn insert_child_session(conn: &Connection, id: &str, parent: &str, task_type: &str) {
        conn.execute(
            "INSERT INTO session (id, project_id, directory, title, task_type, parent_id, time_created, time_updated) \
             VALUES (?1, 'p', '/Users/jack/proj', 'child', ?2, ?3, 1788599956241, 1788599999999)",
            rusqlite::params![id, task_type, parent],
        )
        .unwrap();
    }

    fn assistant_with_tokens(conn: &Connection, id: &str, session: &str, input: u32, output: u32) {
        insert_message(
            conn,
            id,
            session,
            0,
            &format!(
                r#"{{"role":"assistant","time":{{"created":1788599956241}},"modelID":"glm-5","tokens":{{"input":{input},"output":{output}}}}}"#
            ),
        );
        insert_part(
            conn,
            &format!("p-{id}"),
            id,
            session,
            0,
            r#"{"type":"text","text":"ok"}"#,
        );
    }

    /// Parent → subagent child → subagent grandchild, plus a non-subagent row
    /// that merely points at the parent (it is listed as its own session, so
    /// rolling it in would double count).
    fn seed_subagent_tree(conn: &Connection) {
        insert_session(conn, "parent", "/Users/jack/proj", "main", "interactive");
        assistant_with_tokens(conn, "m-parent", "parent", 100, 10);
        insert_child_session(conn, "child", "parent", "subagent_child");
        assistant_with_tokens(conn, "m-child", "child", 200, 20);
        insert_child_session(conn, "grandchild", "child", "subagent_child");
        assistant_with_tokens(conn, "m-grand", "grandchild", 300, 30);
        insert_child_session(conn, "fork", "parent", "interactive");
        assistant_with_tokens(conn, "m-fork", "fork", 999, 99);
    }

    #[test]
    fn subagent_descendants_are_loaded_as_sidechain() {
        // #577: Z Code subagent runs are separate `subagent_child` sessions and
        // never appear in the session list, so their billed usage has to be
        // rolled into the session that spawned them.
        let conn = test_db();
        seed_subagent_tree(&conn);

        let messages = load_messages_with_subagents_conn(&conn, "parent").unwrap();
        let ids: Vec<_> = messages.iter().map(|m| m.uuid.as_str()).collect();
        assert!(ids.contains(&"m-parent"));
        assert!(ids.contains(&"m-child"));
        assert!(ids.contains(&"m-grand"), "descendants are recursive");
        assert!(
            !ids.contains(&"m-fork"),
            "non-subagent children are their own sessions"
        );

        for message in &messages {
            let expected = if message.uuid == "m-parent" {
                None
            } else {
                Some(true)
            };
            assert_eq!(message.is_sidechain, expected, "{}", message.uuid);
        }
    }

    #[test]
    fn descendant_walk_terminates_on_a_parent_cycle() {
        let conn = test_db();
        insert_session(&conn, "a", "/Users/jack/proj", "a", "interactive");
        insert_child_session(&conn, "b", "a", "subagent_child");
        insert_child_session(&conn, "c", "b", "subagent_child");
        conn.execute("UPDATE session SET parent_id = 'c' WHERE id = 'b'", [])
            .unwrap();
        // b and c now point at each other; neither is reachable from a, and the
        // query must still return.
        assert_eq!(
            descendant_subagent_ids(&conn, "a", SessionSchema::inspect(&conn).unwrap()).unwrap(),
            Vec::<String>::new()
        );
        // The session itself is on the cycle but must never be its own
        // descendant, or its messages would be counted twice.
        assert_eq!(
            descendant_subagent_ids(&conn, "b", SessionSchema::inspect(&conn).unwrap()).unwrap(),
            vec!["c".to_string()]
        );
    }

    #[test]
    fn store_without_parent_id_rolls_up_nothing() {
        // Older stores may lack the column; accounting falls back to the
        // session's own messages instead of failing.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&TEST_SCHEMA.replace(" parent_id text,", ""))
            .unwrap();
        insert_session(&conn, "parent", "/Users/jack/proj", "main", "interactive");
        assistant_with_tokens(&conn, "m-parent", "parent", 100, 10);
        let messages = load_messages_with_subagents_conn(&conn, "parent").unwrap();
        assert_eq!(messages.len(), 1);
    }

    #[test]
    fn descendant_lookup_errors_are_not_treated_as_no_subagents() {
        // Only a missing `parent_id` column means "nothing to roll up"; any
        // other failure must surface instead of silently under-counting.
        let conn = test_db();
        insert_session(&conn, "parent", "/Users/jack/proj", "main", "interactive");
        conn.execute_batch("ALTER TABLE session RENAME COLUMN task_type TO kind")
            .unwrap();
        assert!(
            descendant_subagent_ids(&conn, "parent", SessionSchema::inspect(&conn).unwrap())
                .is_err()
        );
    }

    #[test]
    fn child_sessions_list_direct_subagent_runs_only() {
        // #761: the SubAgent panel lists the `subagent_child` rows a session
        // spawned. The grandchild belongs to `child`, and the interactive
        // fork is a session of its own.
        let conn = test_db();
        seed_subagent_tree(&conn);
        insert_child_session(&conn, "child-2", "parent", "subagent_child");
        conn.execute(
            "UPDATE session SET time_created = 1788599956000, title = '' WHERE id = 'child-2'",
            [],
        )
        .unwrap();

        let children = load_child_sessions_conn(&conn, "parent").unwrap();
        let ids: Vec<_> = children.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["child-2", "child"], "oldest first");
        assert_eq!(children[1].title, "child");
        assert_eq!(children[1].message_count, 1);
        assert_eq!(children[0].message_count, 0);

        let grandchildren = load_child_sessions_conn(&conn, "child").unwrap();
        let ids: Vec<_> = grandchildren.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["grandchild"]);
    }

    #[test]
    fn store_without_parent_id_has_no_child_sessions() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&TEST_SCHEMA.replace(" parent_id text,", ""))
            .unwrap();
        insert_session(&conn, "parent", "/Users/jack/proj", "main", "interactive");
        assert!(load_child_sessions_conn(&conn, "parent")
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn session_subagents_command_lists_zcode_children() {
        let (_temp, conn, original) = temp_zcode_home();
        seed_subagent_tree(&conn);
        let subagents = crate::commands::session::get_session_subagents(
            "zcode:///Users/jack/proj#parent".to_string(),
        )
        .await;
        let missing = crate::commands::session::get_session_subagents(
            "zcode:///Users/jack/proj#no-such-session".to_string(),
        )
        .await;
        // The listed path opens through the Z Code reader.
        let child_messages = subagents
            .as_ref()
            .ok()
            .and_then(|s| s.first())
            .map(|s| load_messages(&s.file_path));
        restore_zcode_home(original);

        let subagents = subagents.expect("Z Code subagents load");
        assert_eq!(subagents.len(), 1);
        assert_eq!(subagents[0].agent_id, "child");
        assert_eq!(subagents[0].file_path, "zcode:///Users/jack/proj#child");
        assert_eq!(subagents[0].message_count, 1);
        assert_eq!(subagents[0].summary.as_deref(), Some("child"));
        assert!(missing.expect("unknown session").is_empty());

        let ids: Vec<_> = child_messages
            .expect("a child is listed")
            .expect("child messages")
            .into_iter()
            .map(|m| m.uuid)
            .collect();
        assert_eq!(ids, vec!["m-child".to_string()]);
    }

    #[tokio::test]
    async fn session_token_stats_include_subagents_only_in_billing_total() {
        let (_temp, conn, original) = temp_zcode_home();
        seed_subagent_tree(&conn);
        let session_path = "zcode:///Users/jack/proj#parent";

        let billing = crate::commands::stats::get_session_token_stats(
            session_path.to_string(),
            None,
            None,
            Some("billing_total".to_string()),
        )
        .await;
        let conversation = crate::commands::stats::get_session_token_stats(
            session_path.to_string(),
            None,
            None,
            Some("conversation_only".to_string()),
        )
        .await;
        restore_zcode_home(original);

        let billing = billing.expect("billing stats");
        assert_eq!(billing.total_input_tokens, 100 + 200 + 300);
        assert_eq!(billing.total_output_tokens, 10 + 20 + 30);
        let conversation = conversation.expect("conversation stats");
        assert_eq!(conversation.total_input_tokens, 100);
        assert_eq!(conversation.total_output_tokens, 10);
    }

    #[tokio::test]
    async fn project_total_equals_sum_of_its_sessions_with_subagents() {
        // The invariant from docs/specs/token-stats-consistency-plan.md:
        // project == Σ session, under the same mode. The fork is listed as its
        // own session, so it appears once — in its own row, not the parent's.
        let (_temp, conn, original) = temp_zcode_home();
        seed_subagent_tree(&conn);
        let project_path = "zcode:///Users/jack/proj".to_string();
        let session_paths = [
            "zcode:///Users/jack/proj#parent",
            "zcode:///Users/jack/proj#fork",
        ];

        let mut results = Vec::new();
        for mode in ["billing_total", "conversation_only"] {
            let project = crate::commands::stats::get_project_stats_summary(
                project_path.clone(),
                None,
                None,
                Some(mode.to_string()),
            )
            .await;
            let mut sessions_total = 0u64;
            for path in session_paths {
                if let Ok(stats) = crate::commands::stats::get_session_token_stats(
                    path.to_string(),
                    None,
                    None,
                    Some(mode.to_string()),
                )
                .await
                {
                    sessions_total += stats.total_tokens;
                }
            }
            results.push((mode, project.map(|p| p.total_tokens), sessions_total));
        }
        restore_zcode_home(original);

        for (mode, project_total, sessions_total) in results {
            let project_total = project_total.expect("project stats");
            assert_eq!(project_total, sessions_total, "{mode}");
            // parent 110 + child 220 + grandchild 330 + fork 1098 when
            // subagents count; parent 110 + fork 1098 when they don't.
            let expected = if mode == "billing_total" { 1758 } else { 1208 };
            assert_eq!(project_total, expected, "{mode}");
        }
    }

    #[test]
    fn public_api_round_trip_via_zcode_home() {
        let (_temp, conn, original_env) = temp_zcode_home();
        insert_session(
            &conn,
            "sess-1",
            "/Users/jack/proj",
            "fix the login bug",
            "interactive",
        );
        insert_message(
            &conn,
            "m1",
            "sess-1",
            0,
            r#"{"role":"user","time":{"created":1788599956241}}"#,
        );
        insert_part(
            &conn,
            "p1",
            "m1",
            "sess-1",
            0,
            r#"{"type":"text","text":"why does LOGIN fail?"}"#,
        );

        // detect + base path follow ZCODE_HOME.
        let info = detect().expect("detect with ZCODE_HOME set");
        assert!(info.is_available);
        // Compare path components, not a `/`-joined string: on Windows the
        // base path is `...\cli\db`.
        let base = get_base_path().expect("base path");
        assert!(std::path::Path::new(&base).ends_with(std::path::Path::new("cli").join("db")));

        // scan -> load_sessions -> load_messages through the public fns.
        let projects = scan_projects().unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].actual_path, "/Users/jack/proj");
        let sessions = load_sessions(&projects[0].path, false).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].actual_session_id, "sess-1");
        let messages = load_messages(&sessions[0].session_id).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role.as_deref(), Some("user"));

        // search hits the file-backed store too.
        let hits = search("login", 10).unwrap();
        assert_eq!(hits.len(), 1);

        restore_zcode_home(original_env);
    }

    #[test]
    fn public_api_tolerates_missing_store() {
        let temp = tempfile::TempDir::new().unwrap();
        let original = set_zcode_home(temp.path()); // exists, but no db.sqlite
        assert!(scan_projects().unwrap().is_empty());
        assert!(load_sessions("zcode:///any/dir", false).unwrap().is_empty());
        assert!(search("anything", 10).unwrap().is_empty());
        assert!(load_messages("zcode:///any/dir#sess-x").is_err());
        restore_zcode_home(original);
    }

    #[test]
    fn null_task_type_sessions_are_included() {
        let conn = test_db();
        insert_session(&conn, "sess-1", "/Users/jack/proj", "t", "interactive");
        insert_session(&conn, "sess-null", "/Users/jack/proj", "t", "");
        // NULL task_type via raw SQL (helper always binds a string).
        conn.execute(
            "INSERT INTO session (id, project_id, directory, title, task_type, time_created, time_updated)              VALUES ('sess-null2', 'p', '/Users/jack/proj', 't', NULL, 1, 2)",
            [],
        )
        .unwrap();
        for id in ["sess-1", "sess-null", "sess-null2"] {
            insert_message(
                &conn,
                &format!("m-{id}"),
                id,
                0,
                r#"{"role":"user","time":{"created":1}}"#,
            );
            insert_part(
                &conn,
                &format!("p-{id}"),
                &format!("m-{id}"),
                id,
                0,
                r#"{"type":"text","text":"x"}"#,
            );
        }
        // All three count toward the project and all three load.
        let projects = scan_projects_conn(&conn).unwrap();
        assert_eq!(projects[0].session_count, 3);
        let sessions = load_sessions_conn(&conn, "/Users/jack/proj").unwrap();
        assert_eq!(sessions.len(), 3);
    }

    #[test]
    fn upstream_totals_include_reasoning_and_cache_creation_only_once() {
        // ZCode CLI 0.18.4, toTokenUsageInfo + SqliteSessionStore.saveMessage.
        let conn = test_db();
        insert_session(&conn, "active", "/work", "main", "interactive");
        insert_message(
            &conn,
            "reply",
            "active",
            0,
            r#"{"role":"assistant","tokens":{
            "total":40,"input":31,"output":9,"reasoning":2,"cache":{"read":7,"write":3}
        }}"#,
        );
        insert_part(
            &conn,
            "block",
            "reply",
            "active",
            0,
            r#"{"type":"text","text":"answer"}"#,
        );
        let messages = load_messages_conn(&conn, "active").unwrap();
        let usage = messages[0].usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, Some(21));
        assert_eq!(usage.output_tokens, Some(7));
        assert_eq!(usage.reasoning_tokens, Some(2));
        assert_eq!(usage.cache_creation_input_tokens, Some(3));
        assert_eq!(usage.cache_read_input_tokens, Some(7));
        // Some older messages have no total or report the detailed parts separately.
        for total in [Value::Null, json!(45)] {
            let old = convert_usage(
                &json!({"total":total,"input":31,"output":9,"reasoning":2,"cache":{"read":7,"write":3}}),
            );
            assert_eq!(old.input_tokens, Some(24));
            assert_eq!(old.output_tokens, Some(9));
        }
    }

    #[test]
    fn removed_sessions_cannot_reappear_in_counts_search_or_subagent_usage() {
        for (field, marker) in [(true, false), (false, true), (true, true)] {
            let conn = test_db();
            for id in ["active", "gone"] {
                insert_session(&conn, id, "/work", id, "interactive");
                assistant_with_tokens(&conn, id, id, 10, 3);
            }
            for (id, owner) in [
                ("child", "active"),
                ("under-removed", "gone"),
                ("grandchild", "child"),
            ] {
                insert_child_session(&conn, id, owner, "subagent_child");
                assistant_with_tokens(&conn, id, id, 20, 4);
            }
            if field {
                conn.execute_batch(
                    "ALTER TABLE session ADD COLUMN time_deleted INTEGER;
                    UPDATE session SET time_deleted = 1000 WHERE id IN ('gone','child');",
                )
                .unwrap();
            }
            if marker {
                conn.execute_batch(
                    "CREATE TABLE session_purge(session_id TEXT PRIMARY KEY, state TEXT);
                    INSERT INTO session_purge VALUES ('gone','deleting'),('child','deleted');",
                )
                .unwrap();
            }
            let projects = scan_projects_conn(&conn).unwrap();
            assert_eq!(projects.len(), 1);
            assert_eq!(projects[0].session_count, 1);
            let listed = load_sessions_conn(&conn, "/work").unwrap();
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].actual_session_id, "active");
            let hits = search_conn(&conn, "ok", 10, &SearchFilters::unrestricted()).unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].uuid, "active");
            assert!(load_messages_conn(&conn, "gone").unwrap().is_empty());
            assert!(load_messages_with_subagents_conn(&conn, "gone")
                .unwrap()
                .is_empty());
            assert!(load_child_sessions_conn(&conn, "gone").unwrap().is_empty());
            assert!(load_child_sessions_conn(&conn, "active")
                .unwrap()
                .is_empty());
            let messages = load_messages_with_subagents_conn(&conn, "active").unwrap();
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].uuid, "active");
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM message", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                5
            );
        }
    }

    #[test]
    fn message_primary_keys_break_ties_in_stores_without_rowids() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&TEST_SCHEMA.replace(
            "sequence integer\n            );\n            CREATE TABLE part",
            "sequence integer\n            ) WITHOUT ROWID;\n            CREATE TABLE part",
        ))
        .unwrap();
        insert_session(&conn, "s", "/work", "main", "interactive");
        assistant_with_tokens(&conn, "z", "s", 10, 3);
        assistant_with_tokens(&conn, "a", "s", 10, 3);
        let messages = load_messages_conn(&conn, "s").unwrap();
        assert_eq!(messages[0].uuid, "a");
        assert_eq!(messages[1].uuid, "z");
    }

    #[test]
    fn legacy_null_sequences_follow_ordered_rows_and_equal_times_keep_insertion_order() {
        let conn = test_db();
        insert_session(&conn, "s", "/work", "main", "interactive");
        for id in ["z", "a", "last"] {
            insert_message(&conn, id, "s", 0, r#"{"role":"assistant"}"#);
            insert_part(&conn, id, id, "s", 0, r#"{"type":"text","text":"start"}"#);
        }
        insert_part(
            &conn,
            "late",
            "z",
            "s",
            1,
            r#"{"type":"text","text":"end"}"#,
        );
        conn.execute_batch(
            "UPDATE message SET sequence=NULL WHERE id='last';
                            UPDATE part SET sequence=NULL WHERE id='late';",
        )
        .unwrap();
        let rows = load_messages_conn(&conn, "s").unwrap();
        assert_eq!(
            rows.iter().map(|m| m.uuid.as_str()).collect::<Vec<_>>(),
            ["z", "a", "last"]
        );
        let blocks = rows[0].content.as_ref().unwrap();
        assert_eq!(blocks[0]["text"], "start");
        assert_eq!(blocks[1]["text"], "end");
    }

    #[test]
    fn session_path_roundtrip() {
        let (dir, id) = parse_session_path("zcode:///a/b#sess-9").unwrap();
        assert_eq!(dir, "/a/b");
        assert_eq!(id, "sess-9");
        assert!(parse_session_path("zcode:///no-separator").is_err());
    }
}

#[cfg(test)]
mod outcome_preservation_tests {
    use super::*;
    #[test]
    fn producer_outcome_evidence_is_not_fabricated_or_dropped() {
        let mut out = Vec::new();
        append_message(
            &mut out,
            "s",
            "m",
            0,
            &serde_json::json!({"role":"assistant"}),
            &[
                serde_json::json!({"type":"tool","tool":"Read","callID":"c","state":{"output":"synthetic"}}),
            ],
        );
        assert_eq!(
            out.last().unwrap().content.as_ref().unwrap()[0]["is_error_source"],
            "derived"
        );
    }
}
