//! Trae IDE provider (`ByteDance` VS Code fork) — BEST-EFFORT / reverse-engineered.
//!
//! Trae and Trae CN keep a per-workspace VS Code key-value DB
//! `<UserData>/{Trae,Trae CN}/User/workspaceStorage/<hash>/state.vscdb` (`SQLite`,
//! `ItemTable(key, value)`). Chat state lives under `ByteDance` "icube"
//! keys; we query (in precedence order):
//!   `memento/icube-ai-agent-storage` (primary; value = `{ "list": [Session] }`),
//!   `ChatStore`, `chat.ChatSessionStore.index`, and the install-suffixed
//!   `memento/icube-ai-chat-storage-<n>` / `memento/icube-ai-ng-chat-storage-<n>`
//!   (matched by prefix since `<n>` is account-specific).
//!
//! On Trae CN, `memento/icube-ai-agent-storage` is only the session list
//! (`list[].sessionId`, …): the messages are in
//! `ModularData/ai-agent/database.db`, which is encrypted (measured: no
//! `SQLite format 3` header, 8.000 bits/byte entropy; `trae-cn-usage-tracker`
//! `docs/maintenance/trae-cn-format.md`). Such a session is listed with a
//! notice saying so; the database is not read.
//!
//! ⚠️ The message shapes are NOT from official source — they come from the
//! `trae-chats-exporter` community tool, the keys are install-specific, and the
//! Agent/SOLO-mode content is deeply nested. They have not been verified
//! against a real Trae install. Parsing is therefore defensive (multiple
//! field-name fallbacks) and renders text content; structured tool calls in
//! Agent mode are flattened to text. Treat as provisional.

use crate::commands::session::SearchFilters;
use crate::models::{ClaudeMessage, ClaudeProject, ClaudeSession};
use crate::providers::ProviderInfo;
use crate::utils::{build_provider_message, contains_lowercase};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const PROVIDER: &str = "trae";
const SCHEME: &str = "trae://";
const SESSION_SEP: char = '#';
const SUMMARY_MAX_CHARS: usize = 80;

/// A Trae edition: its data directory under the config dir, and the prefix
/// its project paths carry after `trae://` — one folder opened in both
/// editions has the same workspace hash in each.
struct Edition {
    dir: &'static str,
    prefix: &'static str,
}

const EDITIONS: [Edition; 2] = [
    Edition {
        dir: "Trae",
        prefix: "",
    },
    Edition {
        dir: "Trae CN",
        prefix: "cn/",
    },
];

/// Shown in a session whose messages Trae did not keep in `state.vscdb`.
const ENCRYPTED_NOTICE: &str = "Trae keeps this conversation's messages in its agent database (ModularData/ai-agent/database.db), which is encrypted, so they cannot be shown.";

/// Exact icube keys to try, in precedence order.
const EXACT_KEYS: &[&str] = &[
    "memento/icube-ai-agent-storage",
    "ChatStore",
    "chat.ChatSessionStore.index",
];
/// Prefixes for the install-suffixed icube chat-storage keys.
const KEY_PREFIXES: &[&str] = &[
    "memento/icube-ai-ng-chat-storage-",
    "memento/icube-ai-chat-storage-",
];

/// `<UserData>/<edition>/User/workspaceStorage` (`dirs::config_dir()` resolves to
/// `~/Library/Application Support` on macOS, `~/.config` on Linux, `%APPDATA%`
/// on Windows — matching VS Code-family layout), for each edition installed.
fn storages() -> Vec<(&'static str, PathBuf)> {
    let Some(config) = dirs::config_dir() else {
        return Vec::new();
    };
    EDITIONS
        .iter()
        .map(|e| {
            (
                e.prefix,
                config.join(e.dir).join("User").join("workspaceStorage"),
            )
        })
        // A symlinked root could name another edition's storage (or any
        // folder); it is not read.
        .filter(|(_, dir)| is_real_dir(dir))
        .collect()
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir())
}

fn is_real_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

/// Detect a Trae installation (any workspace with a `state.vscdb`).
pub fn detect() -> Option<ProviderInfo> {
    let storages = storages();
    let (_, first) = storages.first()?;
    Some(ProviderInfo {
        id: PROVIDER.to_string(),
        display_name: "Trae".to_string(),
        is_available: storages
            .iter()
            .any(|(_, storage)| !workspace_dbs(storage).is_empty()),
        base_path: first.to_string_lossy().to_string(),
    })
}

/// Each installed edition's `…/User/workspaceStorage`, for the file watcher
/// and the session-path allowlist.
pub fn base_paths() -> Vec<PathBuf> {
    storages().into_iter().map(|(_, dir)| dir).collect()
}

/// The workspace `state.vscdb` a project key `[cn/]<hash>` names, with the
/// key's project path; `None` for a malformed hash, a missing DB, or a
/// symlinked workspace or DB (as [`workspace_dbs`] skips them).
pub(super) fn workspace_db(key: &str) -> Option<(String, PathBuf)> {
    workspace_db_in(key, &storages())
}

fn workspace_db_in(key: &str, storages: &[(&str, PathBuf)]) -> Option<(String, PathBuf)> {
    let key = key.strip_prefix(SCHEME).unwrap_or(key);
    let (prefix, hash) = match key.strip_prefix("cn/") {
        Some(hash) => ("cn/", hash),
        None => ("", key),
    };
    if !valid_hash(hash) {
        return None;
    }
    let (_, storage) = storages.iter().find(|(p, _)| *p == prefix)?;
    let workspace = storage.join(hash);
    let db = workspace.join("state.vscdb");
    (is_real_dir(&workspace) && is_real_file(&db)).then(|| (project_path_for(prefix, hash), db))
}

// Shared memory only coordinates SQLite readers. Backups, caches and
// extension data under workspaceStorage are unrelated to transcript edits.
const WATCH_FILES: [&str; 3] = ["state.vscdb", "state.vscdb-wal", "state.vscdb-journal"];

/// Only the direct workspace databases can produce a Trae notification.
/// Avoid walking every extension's data when priming either edition.
pub(crate) fn watch_inputs(root: &Path) -> Option<impl Iterator<Item = PathBuf>> {
    if !root.ends_with("workspaceStorage") || !storages().iter().any(|(_, path)| path == root) {
        return None;
    }
    Some(workspace_dbs(root).into_iter().flat_map(|(_, db)| {
        WATCH_FILES
            .into_iter()
            .map(move |name| db.with_file_name(name))
    }))
}

/// The project a changed file belongs to, for the file watcher: a file of
/// workspace `<hash>` (`state.vscdb` or its journal) in an edition's storage
/// refreshes that workspace's project. Returned as `(project, project)`: the
/// change can be any of its sessions.
pub fn watch_event(path: &Path) -> Option<(String, String)> {
    watch_event_in(path, storages)
}

fn watch_event_in(
    path: &Path,
    roots: impl FnOnce() -> Vec<(&'static str, PathBuf)>,
) -> Option<(String, String)> {
    let file = path.file_name()?.to_str()?;
    if !WATCH_FILES.contains(&file) {
        return None;
    }
    let workspace = path.parent()?;
    let hash = workspace.file_name()?.to_str()?;
    let (prefix, _) = roots()
        .into_iter()
        .find(|(_, storage)| workspace.parent() == Some(storage.as_path()))?;
    if !valid_hash(hash) {
        return None;
    }
    let project = project_path_for(prefix, hash);
    Some((project.clone(), project))
}

/// `(hash, state.vscdb path)` for each workspace that has a DB.
fn workspace_dbs(storage: &Path) -> Vec<(String, PathBuf)> {
    WalkDir::new(storage)
        .min_depth(1)
        .max_depth(1)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| !e.path_is_symlink())
        .filter(|e| e.file_type().is_dir())
        .filter_map(|e| {
            let db = e.path().join("state.vscdb");
            if is_real_file(&db) {
                Some((e.file_name().to_string_lossy().to_string(), db))
            } else {
                None
            }
        })
        .collect()
}

/// A workspaceStorage `<hash>` must be a single safe path component (the hash
/// can arrive from untrusted `WebUI` input), guarding `storage.join(hash)` against
/// traversal.
fn valid_hash(hash: &str) -> bool {
    !hash.is_empty() && !hash.contains('/') && !hash.contains('\\') && !hash.contains("..")
}

fn open_db(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("Failed to open Trae DB: {e}"))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| format!("Failed to set busy timeout: {e}"))?;
    Ok(conn)
}

/// Editors and importers may bind the same JSON as TEXT or BLOB. Copy
/// the bytes so the SQLite statement is finished before parsing a large log.
fn icube_bytes(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<Vec<u8>>> {
    Ok(row.get_ref(0)?.as_bytes().ok().map(<[u8]>::to_vec))
}

/// The icube value to read a workspace's sessions from: the first, in key
/// precedence, whose sessions carry messages; else the first that lists
/// sessions at all (a Trae CN session list).
fn read_icube_value(conn: &Connection) -> Result<Option<Value>, String> {
    // Keep the first list-only fallback. A store with actual messages
    // wins immediately, without retaining or decoding lower-priority rows.
    let exact = EXACT_KEYS.iter().map(|key| {
        conn.query_row(
            "SELECT value FROM ItemTable WHERE key = ?1",
            [key],
            icube_bytes,
        )
    });
    let prefixes = KEY_PREFIXES.iter().map(|prefix| {
        conn.query_row(
            "SELECT value FROM ItemTable WHERE key LIKE ?1 ORDER BY key DESC LIMIT 1",
            [format!("{prefix}%")],
            icube_bytes,
        )
    });
    let mut fallback = None;
    for row in exact.chain(prefixes) {
        let raw = match row {
            Ok(Some(value)) => value,
            // A missing key or malformed value can fall through to another
            // key. A locked or unreadable database cannot. In particular,
            // never cache a failed lookup as an empty workspace.
            Err(e) if super::scan_report::is_unreadable_db(&e) => return Err(e.to_string()),
            Ok(None) | Err(_) => continue,
        };
        let Ok(value) = serde_json::from_slice(&raw) else {
            continue;
        };
        let sessions = extract_sessions(&value);
        if sessions.iter().any(|s| !s.messages.is_empty()) {
            return Ok(Some(value));
        }
        if !sessions.is_empty() && fallback.is_none() {
            fallback = Some(value);
        }
    }
    Ok(fallback)
}

/// The workspace folder path from `workspace.json` (folder URI), for display.
fn workspace_folder(db_path: &Path) -> Option<String> {
    let ws_json = db_path.parent()?.join("workspace.json");
    let data = std::fs::read_to_string(ws_json).ok()?;
    let v: Value = serde_json::from_str(&data).ok()?;
    let folder = v.get("folder").and_then(Value::as_str)?;
    // folder is a file:// URI.
    Some(folder.strip_prefix("file://").unwrap_or(folder).to_string())
}

/// Project identity for an edition's workspace `<hash>` — shared by scan and
/// search so search hits group under the scanned project (#672).
fn project_path_for(prefix: &str, hash: &str) -> String {
    format!("{SCHEME}{prefix}{hash}")
}

/// Display name for a workspace folder (or hash fallback): its leaf, else
/// the whole value.
fn project_name_for(folder: &str) -> String {
    Path::new(folder)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| folder.to_string())
}

/// Scan Trae projects — one per workspace that lists chat sessions.
pub fn scan_projects() -> Result<Vec<ClaudeProject>, String> {
    Ok(storages()
        .into_iter()
        .flat_map(|(prefix, storage)| scan_projects_in(prefix, &storage))
        .collect())
}

fn scan_projects_in(prefix: &str, storage: &Path) -> Vec<ClaudeProject> {
    // One state.vscdb open per workspace (5s busy_timeout when locked) — with
    // many workspaces the sequential loop dominated startup. Bounded parallel
    // map, input order preserved; a broken workspace DB just yields None.
    crate::utils::par_map_bounded(workspace_dbs(storage), |(hash, db_path)| {
        scan_workspace(&project_path_for(prefix, &hash), &hash, &db_path)
    })
    .into_iter()
    .flatten()
    .collect()
}

/// One workspace `(hash, state.vscdb)` → one project, or `None` when the DB is
/// unreadable or lists no chat sessions.
fn scan_workspace(project_path: &str, hash: &str, db_path: &Path) -> Option<ClaudeProject> {
    let sessions = workspace_sessions(project_path, db_path).ok()?;
    if sessions.is_empty() {
        return None;
    }
    let folder = workspace_folder(db_path).unwrap_or_else(|| hash.to_string());
    let name = project_name_for(&folder);
    let message_count: usize = sessions.iter().map(|s| s.message_count).sum();
    Some(ClaudeProject {
        name,
        path: project_path.to_string(),
        actual_path: folder,
        session_count: sessions.len(),
        message_count,
        last_modified: String::new(),
        git_info: None,
        provider: Some(PROVIDER.to_string()),
        storage_type: Some("sqlite".to_string()),
        custom_directory_label: None,
    })
}

/// Load the chat sessions for one Trae workspace (`trae://[cn/]<hash>`).
pub fn load_sessions(
    project_path: &str,
    _exclude_sidechain: bool,
) -> Result<Vec<ClaudeSession>, String> {
    let Some((project_path, db_path)) = workspace_db(project_path) else {
        return Ok(vec![]);
    };
    workspace_sessions(&project_path, &db_path)
}

fn workspace_sessions(project_path: &str, db_path: &Path) -> Result<Vec<ClaudeSession>, String> {
    super::summary_cache::try_read(
        PROVIDER,
        Path::new(project_path),
        || {
            super::message_source::Version::database(db_path.to_owned())?
                .optional(db_path.with_file_name("workspace.json"))
        },
        || read_workspace_sessions(project_path, db_path),
    )
}

fn read_workspace_sessions(
    project_path: &str,
    db_path: &Path,
) -> Result<Vec<ClaudeSession>, String> {
    let conn = open_db(db_path)?;
    let Some(value) = read_icube_value(&conn)? else {
        return Ok(vec![]);
    };
    let folder = workspace_folder(db_path).unwrap_or_default();
    let project_name = Path::new(&folder)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    let sessions = extract_sessions(&value)
        .into_iter()
        .map(|s| {
            let summary = s
                .title
                .clone()
                .filter(|t| !t.trim().is_empty())
                .or_else(|| s.first_user_text().map(|t| summarize(&t)))
                .or_else(|| Some(s.id.clone()));
            let created = created_at(&s.id).unwrap_or_default();
            ClaudeSession {
                session_id: format!("{project_path}{SESSION_SEP}{}", s.id),
                actual_session_id: s.id.clone(),
                file_path: format!("{project_path}{SESSION_SEP}{}", s.id),
                project_name: project_name.clone(),
                message_count: s.message_count(),
                first_message_time: created.clone(),
                last_message_time: created.clone(),
                last_modified: created,
                has_tool_use: false,
                has_errors: false,
                summary,
                is_renamed: false,
                provider: Some(PROVIDER.to_string()),
                storage_type: Some("sqlite".to_string()),
                entrypoint: None,
            }
        })
        .collect();
    Ok(sessions)
}

/// Load messages for one Trae session (`trae://[cn/]<hash>#<sessionId>`).
pub fn load_messages(session_path: &str) -> Result<Vec<ClaudeMessage>, String> {
    let (key, session_id) = parse_session_path(session_path)?;
    let Some((_, db_path)) = workspace_db(&key) else {
        return Ok(vec![]);
    };
    let conn = open_db(&db_path)?;
    let Some(value) = read_icube_value(&conn)? else {
        return Ok(vec![]);
    };
    let Some(session) = extract_sessions(&value)
        .into_iter()
        .find(|s| s.id == session_id)
    else {
        return Ok(vec![]);
    };
    Ok(session.to_messages())
}

/// Search across all Trae sessions.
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
    let mut results = Vec::new();
    for (prefix, storage) in storages() {
        search_in(prefix, &storage, query, limit, &mut results, filters);
    }
    results
}

fn search_in(
    prefix: &str,
    storage: &Path,
    query: &str,
    limit: usize,
    results: &mut Vec<ClaudeMessage>,
    filters: &SearchFilters<'_>,
) {
    if results.len() >= limit {
        return;
    }
    let query_lower = query.to_lowercase();
    // Global search also matches the "type" value of our single text block.
    let matches_type = "text".contains(&query_lower);
    for (hash, db_path) in workspace_dbs(storage) {
        let folder = workspace_folder(&db_path).unwrap_or_else(|| hash.clone());
        let project_name = project_name_for(&folder);
        let project_path = project_path_for(prefix, &hash);
        if !filters.matches_project(Some(&project_path), Some(&project_name)) {
            continue;
        }
        let Ok(conn) = open_db(&db_path) else {
            continue;
        };
        let Ok(Some(value)) = read_icube_value(&conn) else {
            continue;
        };
        // A session without messages shows only the notice; nothing to find.
        for session in extract_sessions(&value)
            .into_iter()
            .filter(|s| !s.messages.is_empty() && filters.matches_session(&s.id))
        {
            for (idx, role, text) in session.visible_messages() {
                if !matches_type && !contains_lowercase(&text, &query_lower) {
                    continue;
                }
                let mut msg = session.text_message(idx, role, &text);
                if !filters.matches_message_fields(&msg) {
                    continue;
                }
                msg.project_name = Some(project_name.clone());
                msg.project_path = Some(project_path.clone());
                results.push(msg);
                if results.len() >= limit {
                    return;
                }
            }
        }
    }
}

/// A session's creation time from its id: on Trae CN the first four hex
/// bytes of a session id are its creation second (measured against each
/// session's first turn: median 0 s, worst 144 s, never later). `None` for an
/// id that does not start with eight hex digits naming a plausible time.
fn created_at(id: &str) -> Option<String> {
    let head = id.get(..8)?;
    let seconds = i64::from_str_radix(head, 16).ok()?;
    // 2020-01-01 .. 2100-01-01: anything else is not a timestamp prefix.
    if !(1_577_836_800..4_102_444_800).contains(&seconds) {
        return None;
    }
    chrono::DateTime::from_timestamp(seconds, 0)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

// ============================================================================
// Pure extraction (unit-testable)
// ============================================================================

struct TraeSession<'a> {
    id: String,
    title: Option<String>,
    messages: &'a [Value],
}

impl TraeSession<'_> {
    fn visible_messages(&self) -> impl Iterator<Item = (usize, &'static str, Cow<'_, str>)> + '_ {
        self.messages.iter().enumerate().filter_map(|(idx, msg)| {
            let role = role_of(msg)?;
            let text = message_text(msg)?;
            (!text.is_empty()).then_some((idx, role, text))
        })
    }

    fn message_count(&self) -> usize {
        if self.messages.is_empty() {
            1 // The encrypted-session notice.
        } else {
            self.visible_messages().count()
        }
    }

    fn first_user_text(&self) -> Option<Cow<'_, str>> {
        self.messages.iter().find_map(|m| {
            if role_of(m) == Some("user") {
                message_text(m)
            } else {
                None
            }
        })
    }

    /// The session's messages; a session Trae listed without any shows the
    /// [`ENCRYPTED_NOTICE`] instead.
    fn to_messages(&self) -> Vec<ClaudeMessage> {
        if self.messages.is_empty() {
            return vec![build_provider_message(
                PROVIDER,
                format!("{}-notice", self.id),
                &self.id,
                created_at(&self.id).unwrap_or_default(),
                "system",
                None,
                Some(Value::String(ENCRYPTED_NOTICE.to_string())),
                None,
            )];
        }
        self.visible_messages()
            .map(|(idx, role, text)| self.text_message(idx, role, &text))
            .collect()
    }

    fn text_message(&self, idx: usize, role: &str, text: &str) -> ClaudeMessage {
        build_provider_message(
            PROVIDER,
            format!("{}-{idx}", self.id),
            &self.id,
            String::new(),
            role,
            Some(role),
            Some(json!([{ "type": "text", "text": text }])),
            None,
        )
    }
}

/// Pull the session list out of an icube value (defensive across the known
/// container shapes: `{list:[]}` / `{sessions:{}}` / `{conversations}` /
/// `{entries}` / bare array).
fn extract_sessions(value: &Value) -> Vec<TraeSession<'_>> {
    let containers = ["list", "sessions", "conversations", "entries"];
    let raw: Vec<&Value> = if let Some(arr) = value.as_array() {
        arr.iter().collect()
    } else if let Some(obj) = value.as_object() {
        let mut found = None;
        for key in containers {
            match obj.get(key) {
                Some(Value::Array(a)) => {
                    found = Some(a.iter().collect());
                    break;
                }
                Some(Value::Object(m)) => {
                    found = Some(m.values().collect());
                    break;
                }
                _ => {}
            }
        }
        found.unwrap_or_default()
    } else {
        Vec::new()
    };

    raw.into_iter()
        .filter_map(|s| {
            let id = s
                .get("id")
                .or_else(|| s.get("sessionId"))
                .or_else(|| s.get("key"))
                .and_then(Value::as_str)
                .map(str::to_string)?;
            let title = s
                .get("title")
                .or_else(|| s.get("name"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let messages = ["messages", "conversation", "history", "list", "bubbles"]
                .iter()
                .find_map(|k| s.get(*k).and_then(Value::as_array).map(Vec::as_slice))
                .unwrap_or_default();
            Some(TraeSession {
                id,
                title,
                messages,
            })
        })
        .collect()
}

/// Normalized message role ("user"/"assistant"), mapping Trae's "ai".
fn role_of(msg: &Value) -> Option<&'static str> {
    match msg.get("role").and_then(Value::as_str) {
        Some("user") => Some("user"),
        Some("assistant" | "ai" | "model") => Some("assistant"),
        _ => None,
    }
}

/// Best-effort displayable text for a Trae message: plain-chat fields, plus
/// Agent/SOLO `agentTaskContent.guideline.planItems[]` flattened to text.
fn message_text(msg: &Value) -> Option<Cow<'_, str>> {
    // Counting, previews and misses can borrow plain-chat text from the
    // workspace. Only concatenate when a plan contributes multiple fields.
    let mut text = ["content", "text", "message", "body", "prompt", "response"]
        .into_iter()
        .filter_map(|field| msg.get(field).and_then(clean_content))
        .find(|s| !s.is_empty());

    // Agent/SOLO mode: flatten plan items (thought / toolName / result).
    if let Some(items) = msg
        .get("agentTaskContent")
        .and_then(|a| a.get("guideline"))
        .and_then(|g| g.get("planItems"))
        .and_then(Value::as_array)
    {
        for item in items {
            for f in ["thought", "toolName", "result", "content", "text"] {
                let Some(part) = item
                    .get(f)
                    .and_then(clean_content)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if let Some(body) = &mut text {
                    let body = body.to_mut();
                    body.push('\n');
                    body.push_str(&part);
                } else {
                    text = Some(part);
                }
            }
        }
    }
    text
}

/// Reduce a content value to a string (mirrors the exporter's cleanContent).
fn clean_content(v: &Value) -> Option<Cow<'_, str>> {
    match v {
        Value::String(s) => Some(Cow::Borrowed(s)),
        Value::Object(_) => {
            for path in [
                v.get("data").and_then(|d| d.get("summary")),
                v.get("summary"),
                v.get("content"),
                v.get("text"),
            ]
            .into_iter()
            .flatten()
            {
                if let Some(s) = path.as_str() {
                    return Some(Cow::Borrowed(s));
                }
            }
            Some(Cow::Owned(v.to_string()))
        }
        Value::Null => None,
        other => Some(Cow::Owned(other.to_string())),
    }
}

pub(super) fn parse_session_path(session_path: &str) -> Result<(String, String), String> {
    let rest = session_path.strip_prefix(SCHEME).unwrap_or(session_path);
    rest.split_once(SESSION_SEP)
        .map(|(h, id)| (h.to_string(), id.to_string()))
        .ok_or_else(|| format!("Invalid Trae session path: {session_path}"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locked_store_only_waits_once() {
        crate::providers::scan_report::assert_single_busy_wait(|conn| {
            assert!(read_icube_value(conn).is_err());
        });
    }

    #[test]
    fn listed_count_matches_notices_empty_content_and_agent_plans() {
        for messages in [
            vec![],
            vec![json!({"role":"assistant", "content":""}), Value::Null],
            vec![
                json!({"role":"user", "content":"hello"}),
                json!({"role":"ai", "agentTaskContent":{"guideline":{"planItems":[{"result":"ok"}]}}}),
            ],
        ] {
            let session = TraeSession {
                id: "one".to_owned(),
                title: None,
                messages: &messages,
            };
            assert_eq!(session.message_count(), session.to_messages().len());
        }
    }

    #[test]
    fn extract_sessions_from_list_container() {
        let value = json!({
            "list": [
                {
                    "id": "sess-a", "title": "Fix LOGIN",
                    "messages": [
                        { "role": "user", "content": "why does LOGIN fail?" },
                        { "role": "assistant", "content": "Checking" }
                    ]
                },
                { "id": "empty", "messages": [] }
            ]
        });
        let sessions = extract_sessions(&value);
        // A listed session without messages is kept (it shows the notice).
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[1].messages.len(), 0);
        assert_eq!(sessions[0].id, "sess-a");
        assert_eq!(sessions[0].title.as_deref(), Some("Fix LOGIN"));
        let msgs = sessions[0].to_messages();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role.as_deref(), Some("user"));
        assert_eq!(msgs[0].provider.as_deref(), Some("trae"));
        assert_eq!(
            msgs[0].content.as_ref().unwrap()[0]["text"],
            "why does LOGIN fail?"
        );
    }

    #[test]
    fn extract_sessions_from_object_map_and_ai_role() {
        let value = json!({
            "sessions": {
                "k1": { "sessionId": "s1", "name": "chat", "conversation": [
                    { "role": "ai", "text": "hello" }
                ] }
            }
        });
        let sessions = extract_sessions(&value);
        assert_eq!(sessions.len(), 1);
        let msgs = sessions[0].to_messages();
        assert_eq!(msgs[0].role.as_deref(), Some("assistant")); // ai -> assistant
        assert_eq!(msgs[0].content.as_ref().unwrap()[0]["text"], "hello");
    }

    #[test]
    fn message_text_agent_mode_flattens_plan_items() {
        let msg = json!({
            "role": "assistant",
            "agentTaskContent": { "guideline": { "planItems": [
                { "thought": "I'll search", "toolName": "grep", "result": "found in auth.rs" }
            ] } }
        });
        let text = message_text(&msg).unwrap();
        assert!(text.contains("I'll search"));
        assert!(text.contains("grep"));
        assert!(text.contains("auth.rs"));
    }

    #[test]
    fn clean_content_object_summary() {
        assert_eq!(clean_content(&json!("hi")).as_deref(), Some("hi"));
        assert_eq!(
            clean_content(&json!({ "data": { "summary": "S" } })).as_deref(),
            Some("S")
        );
        assert_eq!(clean_content(&json!({ "text": "T" })).as_deref(), Some("T"));
        assert!(clean_content(&Value::Null).is_none());
    }

    #[test]
    fn parse_session_path_splits() {
        let (h, id) = parse_session_path("trae://abc123#sess-1").unwrap();
        assert_eq!(h, "abc123");
        assert_eq!(id, "sess-1");
        assert!(parse_session_path("trae://no-sep").is_err());
    }

    #[test]
    fn valid_hash_rejects_traversal() {
        assert!(valid_hash("3b1c9f0a2e"));
        assert!(!valid_hash("../../etc"));
        assert!(!valid_hash("a/b"));
        assert!(!valid_hash("a\\b"));
        assert!(!valid_hash(""));
    }

    /// A corrupt workspace state.vscdb must not fail the whole scan — valid
    /// sibling workspaces still come back.
    #[test]
    fn scan_projects_in_tolerates_corrupt_workspace_db() {
        let tmp = tempfile::TempDir::new().unwrap();

        // Valid workspace: real SQLite ItemTable with an icube session list.
        let ok_ws = tmp.path().join("hash-ok");
        std::fs::create_dir_all(&ok_ws).unwrap();
        {
            let conn = Connection::open(ok_ws.join("state.vscdb")).unwrap();
            conn.execute(
                "CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value TEXT)",
                [],
            )
            .unwrap();
            let value = json!({
                "list": [{
                    "id": "sess-1",
                    "title": "Fix bug",
                    "messages": [{ "role": "user", "content": "hello" }]
                }]
            })
            .to_string();
            conn.execute(
                "INSERT INTO ItemTable (key, value) VALUES ('memento/icube-ai-agent-storage', ?1)",
                [&value],
            )
            .unwrap();
        }
        std::fs::write(
            ok_ws.join("workspace.json"),
            r#"{"folder":"file:///Users/me/ok-proj"}"#,
        )
        .unwrap();

        // Corrupt workspace: state.vscdb is not a SQLite file at all.
        let bad_ws = tmp.path().join("hash-bad");
        std::fs::create_dir_all(&bad_ws).unwrap();
        std::fs::write(bad_ws.join("state.vscdb"), b"this is not a sqlite database").unwrap();

        let projects = scan_projects_in("", tmp.path());
        assert_eq!(projects.len(), 1, "only the valid workspace: {projects:?}");
        assert_eq!(projects[0].name, "ok-proj");
        assert_eq!(projects[0].session_count, 1);
    }

    #[test]
    fn search_hits_carry_scanned_project_path_for_same_named_folders() {
        let tmp = tempfile::TempDir::new().unwrap();
        for (hash, folder) in [
            ("hash-a", "/work/client-a/app"),
            ("hash-b", "/work/client-b/app"),
        ] {
            let ws = tmp.path().join(hash);
            std::fs::create_dir_all(&ws).unwrap();
            let conn = Connection::open(ws.join("state.vscdb")).unwrap();
            conn.execute("CREATE TABLE ItemTable (key TEXT, value TEXT)", [])
                .unwrap();
            let value = json!({ "list": [{ "id": hash,
                "messages": [{ "role": "user", "content": "needle" }] }] })
            .to_string();
            conn.execute(
                "INSERT INTO ItemTable VALUES ('memento/icube-ai-agent-storage', ?1)",
                [&value],
            )
            .unwrap();
            std::fs::write(
                ws.join("workspace.json"),
                json!({ "folder": format!("file://{folder}") }).to_string(),
            )
            .unwrap();
        }

        let projects = scan_projects_in("", tmp.path());
        let path_of = |folder: &str| {
            projects
                .iter()
                .find(|p| p.actual_path == folder)
                .map(|p| p.path.clone())
                .unwrap()
        };
        let a = path_of("/work/client-a/app");
        let b = path_of("/work/client-b/app");
        assert_ne!(a, b);

        let mut hits = Vec::new();
        search_in(
            "",
            tmp.path(),
            "needle",
            10,
            &mut hits,
            &SearchFilters::unrestricted(),
        );
        assert_eq!(hits.len(), 2);
        for hit in &hits {
            // Each fixture session id is its workspace hash.
            let expected = if hit.session_id == "hash-a" { &a } else { &b };
            assert_eq!(hit.project_path.as_ref(), Some(expected));
            assert_eq!(hit.project_name.as_deref(), Some("app"));
        }
    }

    /// A Trae CN workspace: `memento/icube-ai-agent-storage` lists sessions
    /// (`list[].sessionId`) and holds no messages — they are in the encrypted
    /// agent database. Each session is still listed, under a `cn/` project
    /// path, dated by its id, with one notice in place of the messages.
    #[test]
    fn trae_cn_session_list_is_shown_with_the_encrypted_notice() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ws = tmp.path().join("hash-cn");
        std::fs::create_dir_all(&ws).unwrap();
        let conn = Connection::open(ws.join("state.vscdb")).unwrap();
        conn.execute("CREATE TABLE ItemTable (key TEXT, value TEXT)", [])
            .unwrap();
        let value = json!({ "list": [
            { "sessionId": "68e4f0a1c2d3e4f5a6b7c8d9", "agent_id": "builder", "modelId": "m" }
        ] })
        .to_string();
        conn.execute(
            "INSERT INTO ItemTable VALUES ('memento/icube-ai-agent-storage', ?1)",
            [&value],
        )
        .unwrap();
        drop(conn);

        let projects = scan_projects_in("cn/", tmp.path());
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].path, "trae://cn/hash-cn");
        assert_eq!(projects[0].session_count, 1);
        assert_eq!(projects[0].message_count, 1, "the notice");

        let conn = open_db(&ws.join("state.vscdb")).unwrap();
        let value = read_icube_value(&conn).unwrap().unwrap();
        let sessions = extract_sessions(&value);
        let messages = sessions[0].to_messages();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].message_type, "system");
        assert_eq!(messages[0].content, Some(json!(ENCRYPTED_NOTICE)));
        // 0x68e4f0a1 seconds.
        assert_eq!(messages[0].timestamp, "2025-10-07T10:51:13Z");

        let mut hits = Vec::new();
        search_in(
            "cn/",
            tmp.path(),
            "encrypted",
            10,
            &mut hits,
            &SearchFilters::unrestricted(),
        );
        assert!(hits.is_empty(), "the notice is not conversation text");
    }

    #[test]
    fn created_at_reads_only_a_plausible_hex_second_prefix() {
        assert_eq!(
            created_at("68e4f0a1-rest").as_deref(),
            Some("2025-10-07T10:51:13Z")
        );
        assert_eq!(created_at("sess-1"), None);
        assert_eq!(created_at("00000001abc"), None, "1970 is not a session");
    }

    /// A value whose sessions carry messages wins over an earlier key that
    /// only lists sessions.
    #[test]
    fn json_bytes_work_for_exact_and_prefixed_keys_after_invalid_blobs() {
        for key in ["ChatStore", "memento/icube-ai-chat-storage-install"] {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute("CREATE TABLE ItemTable (key TEXT, value TEXT)", [])
                .unwrap();
            conn.execute(
                "INSERT INTO ItemTable VALUES (?1, X'FF00')",
                [EXACT_KEYS[0]],
            )
            .unwrap();
            let value =
                json!({"list": [{"id":"one", "messages":[{"role":"user","content":"검색"}]}]});
            conn.execute(
                "INSERT INTO ItemTable VALUES (?1, ?2)",
                rusqlite::params![key, serde_json::to_vec(&value).unwrap()],
            )
            .unwrap();
            assert_eq!(read_icube_value(&conn).unwrap(), Some(value));
        }
    }

    #[test]
    fn limited_search_matches_displayed_blocks_and_original_indices() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ws = tmp.path().join("project");
        std::fs::create_dir(&ws).unwrap();
        let path = ws.join("state.vscdb");
        let conn = Connection::open(&path).unwrap();
        conn.execute("CREATE TABLE ItemTable (key TEXT, value TEXT)", [])
            .unwrap();
        let value = json!({"list": [
            {"id":"one", "messages":[
                {"role":"user", "content":""},
                {"role":"user", "content":{"data":{"summary":"검색"}}},
                {"role":"ai", "content":"TOP", "agentTaskContent":{"guideline":{
                    "planItems":[{"thought":"SEARCH", "result":"found"}]
                }}},
                {"role":"user", "content":"Search"}
            ]},
            {"id":"list-only"}
        ]});
        conn.execute(
            "INSERT INTO ItemTable VALUES ('ChatStore', ?1)",
            [value.to_string()],
        )
        .unwrap();
        let displayed = extract_sessions(&value)[0].to_messages();
        for (query, index) in [("검색", 0), ("TEXT", 0), ("top\nsearch", 1), ("search", 1)] {
            let mut hits = Vec::new();
            search_in(
                "",
                tmp.path(),
                query,
                1,
                &mut hits,
                &SearchFilters::unrestricted(),
            );
            assert_eq!(hits.len(), 1, "{query}");
            assert_eq!(hits[0].uuid, displayed[index].uuid);
            assert_eq!(hits[0].content, displayed[index].content);
        }
    }

    #[test]
    fn read_icube_value_prefers_sessions_with_messages() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE ItemTable (key TEXT, value TEXT)", [])
            .unwrap();
        for (key, value) in [
            (
                "memento/icube-ai-agent-storage",
                json!({ "list": [{ "sessionId": "s1" }] }),
            ),
            (
                "ChatStore",
                json!({ "list": [{ "id": "s1", "messages": [{ "role": "user", "content": "hi" }] }] }),
            ),
        ] {
            conn.execute(
                "INSERT INTO ItemTable VALUES (?1, ?2)",
                [key, &value.to_string()],
            )
            .unwrap();
        }
        let value = read_icube_value(&conn).unwrap().unwrap();
        let sessions = extract_sessions(&value);
        assert_eq!(sessions[0].messages.len(), 1);
    }

    #[cfg(unix)]
    fn workspace(storage: &Path, hash: &str) -> PathBuf {
        let ws = storage.join(hash);
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("state.vscdb"), b"").unwrap();
        ws
    }

    #[test]
    fn a_workspace_db_change_refreshes_its_editions_project() {
        let tmp = tempfile::TempDir::new().unwrap();
        let trae = tmp.path().join("Trae/User/workspaceStorage");
        let cn = tmp.path().join("Trae CN/User/workspaceStorage");
        let storages = [("", trae.clone()), ("cn/", cn.clone())];
        let project = |p: &str| Some((p.to_string(), p.to_string()));

        assert_eq!(
            watch_event_in(&cn.join("abc/state.vscdb"), || storages.to_vec()),
            project("trae://cn/abc")
        );
        assert_eq!(
            watch_event_in(&trae.join("abc/state.vscdb-journal"), || storages.to_vec()),
            project("trae://abc")
        );
        assert_eq!(
            watch_event_in(&cn.join("abc/state.vscdb-wal"), || storages.to_vec()),
            project("trae://cn/abc")
        );
        for unrelated in ["state.vscdb-shm", "state.vscdb.bak", "state.vscdb-other"] {
            assert_eq!(
                watch_event_in(&trae.join("abc").join(unrelated), || storages.to_vec()),
                None
            );
        }
        assert_eq!(
            watch_event_in(&cn.join("abc/workspace.json"), || storages.to_vec()),
            None
        );
        assert_eq!(
            watch_event_in(&cn.join("abc/deeper/state.vscdb"), || storages.to_vec()),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_workspaces_and_dbs_are_not_opened_by_key() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::TempDir::new().unwrap();
        let storage = tmp.path().join("storage");
        let outside = workspace(&tmp.path().join("outside"), "real");
        workspace(&storage, "ok");
        symlink(&outside, storage.join("linked-ws")).unwrap();
        std::fs::create_dir_all(storage.join("linked-db")).unwrap();
        symlink(
            outside.join("state.vscdb"),
            storage.join("linked-db/state.vscdb"),
        )
        .unwrap();
        let storages = [("", storage)];

        assert!(workspace_db_in("trae://ok", &storages).is_some());
        assert!(workspace_db_in("trae://linked-ws", &storages).is_none());
        assert!(workspace_db_in("trae://linked-db", &storages).is_none());
    }
}
