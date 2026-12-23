//! Mistral Vibe CLI provider.
//!
//! Two on-disk layouts are supported:
//!
//! - **Legacy transcript** — `~/.vibe/logs/session/<session>/` holding
//!   `meta.json` + `messages.jsonl` (one OpenAI-style message per line).
//! - **Unified session store** (current Vibe) —
//!   `~/.vibe/logs/session/unified/<session-id>/` holding `meta.json` plus an
//!   event-sourced store: content-addressed `chunks/<sha256>.json` files and
//!   `generations/<seq>/` snapshots. The latest generation's `manifest.json`
//!   names two ordered chunk lists, each chunk being a JSON array:
//!   - `projection_state.chunks` — the public projection, the complete
//!     conversation as the user saw it. Entries are flat and typed:
//!     `message` (`user` / `assistant`), `reasoning`, `effect` (a tool call
//!     and its result merged) and `checkpoint` (`kind: "compaction"` marks a
//!     compaction). It survives compaction, so it is the source when present.
//!   - `checkpoint.chunks` — the model-facing history, entries wrapping an
//!     OpenAI-style message
//!     (`{ "message": { "role": ..., "content": [...] }, "source": "history" }`).
//!     After a compaction it holds only the summary and the turns since, so
//!     it is the fallback for sessions without a projection.

use super::ProviderInfo;
use crate::commands::session::SearchFilters;
use crate::models::{ClaudeMessage, ClaudeProject, ClaudeSession};
use crate::utils::{build_provider_message, is_symlink, search_json_value_case_insensitive};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

const PROVIDER_ID: &str = "vibe";
const SESSIONS_DIR: &str = "logs/session";
const UNIFIED_SESSIONS_DIR: &str = "logs/session/unified";
const METADATA_FILE: &str = "meta.json";
const MESSAGES_FILE: &str = "messages.jsonl";
const CHUNKS_DIR: &str = "chunks";
const GENERATIONS_DIR: &str = "generations";
const MANIFEST_FILE: &str = "manifest.json";
const CURRENT_FILE: &str = "CURRENT";
const SCHEME: &str = "vibe://";
const PROJECTION_SECTION: &str = "projection_state";

pub fn detect() -> Option<ProviderInfo> {
    let base = get_base_path()?;
    let sessions_path = Path::new(&base).join(SESSIONS_DIR);

    Some(ProviderInfo {
        id: PROVIDER_ID.to_string(),
        display_name: "Mistral Vibe".to_string(),
        base_path: base,
        is_available: sessions_path.exists() && sessions_path.is_dir(),
    })
}

pub fn get_base_path() -> Option<String> {
    if let Ok(env_val) = std::env::var("VIBE_HOME") {
        let path = PathBuf::from(&env_val);
        let absolute_path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir().ok()?.join(path)
        };
        if absolute_path.exists() {
            let normalized = absolute_path.canonicalize().unwrap_or(absolute_path);
            return Some(normalized.to_string_lossy().to_string());
        }
    }

    let default = crate::utils::home_dir()?.join(".vibe");
    if default.exists() {
        let normalized = default.canonicalize().unwrap_or(default);
        Some(normalized.to_string_lossy().to_string())
    } else {
        None
    }
}

/// Scan a Vibe base path and group its sessions into projects by working
/// directory.
pub fn scan_projects_from_path(base_path: &str) -> Result<Vec<ClaudeProject>, String> {
    crate::utils::require_absolute_path(base_path, "Vibe base path")?;
    let base = Path::new(base_path);

    let mut by_cwd: HashMap<String, ProjectAccumulator> = HashMap::new();

    for session_dir in collect_session_dirs(base) {
        if let Some(info) = extract_session_info(&session_dir) {
            let cwd = info.cwd.unwrap_or_else(|| "unknown".to_string());
            let agg = by_cwd.entry(cwd).or_default();
            agg.session_count += 1;
            agg.message_count += info.message_count;
            agg.storage_type = Some(info.storage_type);
            if info.last_modified > agg.last_modified {
                agg.last_modified = info.last_modified;
            }
        }
    }

    let mut projects: Vec<ClaudeProject> = by_cwd
        .into_iter()
        .map(|(cwd, agg)| {
            let name = Path::new(&cwd)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| cwd.clone());

            ClaudeProject {
                name,
                path: format!("{SCHEME}{cwd}"),
                actual_path: cwd,
                session_count: agg.session_count,
                message_count: agg.message_count,
                last_modified: agg.last_modified,
                git_info: None,
                provider: Some(PROVIDER_ID.to_string()),
                storage_type: agg.storage_type,
                custom_directory_label: None,
            }
        })
        .collect();

    projects.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
    Ok(projects)
}

pub fn scan_projects() -> Result<Vec<ClaudeProject>, String> {
    let base = get_base_path().ok_or("Vibe base path not found")?;
    scan_projects_from_path(&base)
}

pub fn load_sessions(
    project_path: &str,
    exclude_sidechain: bool,
) -> Result<Vec<ClaudeSession>, String> {
    let base = get_base_path().ok_or("Vibe base path not found")?;
    load_sessions_from_base_path(&base, project_path, exclude_sidechain)
}

/// Load the sessions of one project from a Vibe base path.
pub fn load_sessions_from_base_path(
    base_path: &str,
    project_path: &str,
    _exclude_sidechain: bool,
) -> Result<Vec<ClaudeSession>, String> {
    let target_cwd = project_path.strip_prefix(SCHEME).unwrap_or(project_path);
    let mut sessions = Vec::new();

    for session_dir in collect_session_dirs(Path::new(base_path)) {
        let Some(info) = extract_session_info(&session_dir) else {
            continue;
        };
        if info.cwd.as_deref().unwrap_or("unknown") != target_cwd {
            continue;
        }

        let project_name = Path::new(target_cwd)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| target_cwd.to_string());

        sessions.push(ClaudeSession {
            session_id: info.session_id.clone(),
            actual_session_id: info.session_id,
            file_path: session_dir.to_string_lossy().to_string(),
            project_name,
            message_count: info.message_count,
            first_message_time: info.first_message_time,
            last_message_time: info.last_message_time,
            last_modified: info.last_modified,
            has_tool_use: info.has_tool_use,
            has_errors: false,
            summary: info.summary,
            is_renamed: info.is_renamed,
            provider: Some(PROVIDER_ID.to_string()),
            storage_type: Some(info.storage_type),
            entrypoint: None,
        });
    }

    sessions.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
    Ok(sessions)
}

pub(super) fn message_source(session_path: &str) -> Option<super::message_source::Version> {
    let dir = validate_session_dir(&get_base_path()?, session_path).ok()?;
    store_version(&dir)
}

fn store_version(dir: &Path) -> Option<super::message_source::Version> {
    use super::message_source::Version;
    if is_symlink(dir) {
        return None;
    }
    let mut version = Version::file(dir.join(METADATA_FILE))?;
    let chunks = dir.join(CHUNKS_DIR);
    if !chunks.is_dir() {
        return version.optional(dir.join(MESSAGES_FILE));
    }
    if is_symlink(&chunks) {
        return None;
    }
    // Re-resolve the active generation. The lists and their order are inputs,
    // even when a switch changes no chunk on disk.
    let manifest = resolve_manifest_chunks(dir)?;
    if !manifest.projection_intact {
        return None;
    }
    version = version.optional(active_manifest(dir)?)?;
    for hash in manifest.checkpoint.iter().chain(&manifest.projection) {
        version = version.optional(chunks.join(format!("{hash}.json")))?;
    }
    Some(version)
}

pub fn load_messages(session_path: &str) -> Result<Vec<ClaudeMessage>, String> {
    let base = get_base_path().ok_or("Vibe base path not found")?;
    load_messages_from_base_path(&base, session_path)
}

/// Load one session's messages from a Vibe base path, reading either the
/// legacy `messages.jsonl` transcript or the unified session store.
pub fn load_messages_from_base_path(
    base_path: &str,
    session_path: &str,
) -> Result<Vec<ClaudeMessage>, String> {
    read_messages(base_path, session_path).map(|(messages, _)| messages)
}

/// Legacy images can refer to snapshots created or removed independently of
/// the transcript. A missing image also prevents reuse of its rendered rows.
pub(crate) fn load_for_window(session_path: &str) -> Result<(Vec<ClaudeMessage>, bool), String> {
    let base = get_base_path().ok_or("Vibe base path not found")?;
    read_messages(&base, session_path)
}

fn read_messages(
    base_path: &str,
    session_path: &str,
) -> Result<(Vec<ClaudeMessage>, bool), String> {
    let session_dir = validate_session_dir(base_path, session_path)?;
    let metadata = read_json_file(&session_dir.join(METADATA_FILE))?;
    let session_id = metadata
        .get("session_id")
        .and_then(Value::as_str)
        .or_else(|| session_dir.file_name().and_then(|n| n.to_str()))
        .unwrap_or("vibe-session")
        .to_string();
    let timestamp = metadata
        .get("start_time")
        .and_then(Value::as_str)
        .map(normalize_timestamp)
        .unwrap_or_default();

    // Unified session store: the projection (or, without one, the checkpoint).
    if session_dir.join(CHUNKS_DIR).is_dir() {
        let entries = load_store_entries(&session_dir);
        return Ok((build_conversation(&entries, &session_id, &timestamp), true));
    }

    // Legacy transcript: one OpenAI-style message per line.
    let values = read_jsonl_values(&session_dir.join(MESSAGES_FILE))?;
    let mut messages = Vec::new();
    let mut counter = 0u64;

    let mut reusable = true;
    for value in values {
        reusable &= value
            .get("images")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty);
        let role = value.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "system" {
            continue;
        }
        if let Some(message) = convert_message(
            &value,
            role,
            &session_id,
            &timestamp,
            &mut counter,
            &session_dir,
        ) {
            messages.push(message);
        }
    }

    Ok((messages, reusable))
}

pub fn search(query: &str, limit: usize) -> Result<Vec<ClaudeMessage>, String> {
    search_with_filters(query, limit, &SearchFilters::unrestricted())
}

pub(crate) fn search_with_filters(
    query: &str,
    limit: usize,
    filters: &SearchFilters<'_>,
) -> Result<Vec<ClaudeMessage>, String> {
    let base = get_base_path().ok_or("Vibe base path not found")?;
    search_filtered(&base, query, limit, filters)
}

pub fn search_from_base_path(
    base_path: &str,
    query: &str,
    limit: usize,
) -> Result<Vec<ClaudeMessage>, String> {
    search_filtered(base_path, query, limit, &SearchFilters::unrestricted())
}

fn search_filtered(
    base_path: &str,
    query: &str,
    limit: usize,
    filters: &SearchFilters<'_>,
) -> Result<Vec<ClaudeMessage>, String> {
    let query_lower = query.to_lowercase();
    let mut results = Vec::new();

    for project in scan_projects_from_path(base_path)? {
        if !filters.matches_project(Some(&project.path), Some(&project.name)) {
            continue;
        }
        for session in load_sessions_from_base_path(base_path, &project.path, false)? {
            for mut message in load_messages_from_base_path(base_path, &session.file_path)? {
                if !filters.matches_message(&message) {
                    continue;
                }
                if let Some(content) = &message.content {
                    if search_json_value_case_insensitive(content, &query_lower) {
                        message.project_name = Some(project.name.clone());
                        message.project_path = Some(project.path.clone());
                        results.push(message);
                        if results.len() >= limit {
                            return Ok(results);
                        }
                    }
                }
            }
        }
    }

    Ok(results)
}

/// Collect Vibe session directories under `logs/session`.
///
/// Legacy sessions live directly under `logs/session/<session>/` (with
/// `meta.json` + `messages.jsonl`); current Vibe stores them one level deeper
/// under `logs/session/unified/<session-id>/` (with `meta.json` + `chunks/`).
/// Sibling directories such as `active/` (lock files) and `plugins/` carry no
/// `meta.json` and are skipped.
fn collect_session_dirs(base: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for container in [base.join(SESSIONS_DIR), base.join(UNIFIED_SESSIONS_DIR)] {
        let Ok(read_dir) = fs::read_dir(&container) else {
            continue;
        };
        for entry in read_dir.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() || !file_type.is_dir() {
                continue;
            }
            let dir = entry.path();
            if is_session_dir(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

/// A session directory carries `meta.json` plus either the unified store's
/// `chunks/` directory or the legacy `messages.jsonl` transcript. Symlinks
/// are rejected so a session never resolves outside the sessions root.
fn is_session_dir(dir: &Path) -> bool {
    if is_symlink(dir) || !dir.is_dir() {
        return false;
    }
    let metadata = dir.join(METADATA_FILE);
    if is_symlink(&metadata) || !metadata.is_file() {
        return false;
    }
    let chunks = dir.join(CHUNKS_DIR);
    if !is_symlink(&chunks) && chunks.is_dir() {
        return true;
    }
    let messages = dir.join(MESSAGES_FILE);
    !is_symlink(&messages) && messages.is_file()
}

/// The conversation records of a unified session store, split by origin.
#[derive(Debug, Default)]
struct StoreEntries {
    /// Model-facing history: entries wrapping a message
    /// (`{ "message": {...}, "source": ... }`).
    checkpoint: Vec<Value>,
    /// Public projection: flat `message` / `reasoning` / `effect` /
    /// `checkpoint` entries.
    projection: Vec<Value>,
}

/// Read the ordered checkpoint and projection entries from a unified store.
///
/// The latest generation's `manifest.json` lists the ordered chunks of both
/// histories, so the manifest is the source of truth for membership and
/// ordering. When no manifest is readable (crashed or in-progress session),
/// fall back to every chunk ordered by modification time, then by file name,
/// and tell the two histories apart by entry shape.
fn load_store_entries(session_dir: &Path) -> StoreEntries {
    let chunks_dir = session_dir.join(CHUNKS_DIR);
    if is_symlink(&chunks_dir) {
        return StoreEntries::default();
    }

    if let Some(chunks) = resolve_manifest_chunks(session_dir) {
        let chunk_path = |hash: &String| chunks_dir.join(format!("{hash}.json"));
        let checkpoint = chunks
            .checkpoint
            .iter()
            .flat_map(|hash| read_chunk_file(&chunk_path(hash)))
            .collect();
        // A projection prefix is not the conversation: if any listed chunk is
        // unusable (an invalid name, or unreadable, for example a torn write),
        // drop the projection so the checkpoint is used instead of showing a
        // truncated history as complete.
        let projection = if chunks.projection_intact {
            chunks
                .projection
                .iter()
                .map(|hash| read_chunk_file_checked(&chunk_path(hash)))
                .collect::<Option<Vec<_>>>()
                .map_or_else(Vec::new, |parts| parts.into_iter().flatten().collect())
        } else {
            Vec::new()
        };
        return StoreEntries {
            checkpoint,
            projection,
        };
    }

    let mut chunk_files: Vec<PathBuf> = Vec::new();
    if let Ok(read_dir) = fs::read_dir(&chunks_dir) {
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            if is_symlink(&path) {
                continue;
            }
            chunk_files.push(path);
        }
    }
    // Chunks written within one filesystem timestamp tick share an mtime (common
    // on Linux), and `read_dir` order is filesystem-dependent, so break ties on
    // the file name to keep the fallback order deterministic.
    chunk_files.sort_by_cached_key(|path| {
        let modified = fs::metadata(path)
            .and_then(|meta| meta.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        (
            modified,
            path.file_name().map(std::ffi::OsStr::to_os_string),
        )
    });
    let mut entries = StoreEntries::default();
    for path in chunk_files {
        for entry in read_chunk_file(&path) {
            // Checkpoint entries wrap a message object; a projection
            // `checkpoint` entry also has a `message` key, but it is a string.
            if entry.get("message").is_some_and(Value::is_object) {
                entries.checkpoint.push(entry);
            } else if entry.get("type").is_some_and(Value::is_string) {
                entries.projection.push(entry);
            }
        }
    }
    entries
}

/// Chunk hashes and generation names come from store files (`manifest.json`,
/// `CURRENT`) and are untrusted: only single file-name components are
/// accepted, so a malformed store cannot make the provider read outside its
/// session directory.
fn is_safe_store_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Ordered chunk hashes of the latest generation, per history.
struct ManifestChunks {
    checkpoint: Vec<String>,
    projection: Vec<String>,
    /// `false` when the manifest lists a projection chunk that is not a safe
    /// chunk name, so `projection` is only part of the history.
    projection_intact: bool,
}

/// Resolve the manifest of the current generation or the most recent fallback.
fn active_manifest(session_dir: &Path) -> Option<PathBuf> {
    let generations = session_dir.join(GENERATIONS_DIR);
    if is_symlink(&generations) {
        return None;
    }
    let generation = current_generation(session_dir)
        .filter(|name| is_safe_store_name(name))
        .filter(|name| {
            let dir = generations.join(name);
            !is_symlink(&dir) && dir.join(MANIFEST_FILE).is_file()
        })
        .or_else(|| latest_generation(&generations))?;
    Some(generations.join(generation).join(MANIFEST_FILE))
}

fn resolve_manifest_chunks(session_dir: &Path) -> Option<ManifestChunks> {
    let manifest = read_json_file(&active_manifest(session_dir)?).ok()?;
    let (checkpoint, _) = manifest_chunk_hashes(&manifest, "checkpoint");
    let (projection, projection_intact) = manifest_chunk_hashes(&manifest, PROJECTION_SECTION);
    let chunks = ManifestChunks {
        checkpoint,
        projection,
        projection_intact,
    };
    // A manifest whose projection list holds an invalid name is still a
    // manifest: do not fall back to scanning unreferenced chunks.
    if chunks.checkpoint.is_empty() && chunks.projection.is_empty() && chunks.projection_intact {
        None
    } else {
        Some(chunks)
    }
}

/// The safe chunk hashes a manifest section (`checkpoint` or
/// `projection_state`) lists, in order, and whether every listed entry was a
/// safe hash (`false` when an entry was skipped).
fn manifest_chunk_hashes(manifest: &Value, section: &str) -> (Vec<String>, bool) {
    let Some(chunks) = manifest
        .get(section)
        .and_then(|section| section.get("chunks"))
        .and_then(Value::as_array)
    else {
        return (Vec::new(), true);
    };
    let hashes: Vec<String> = chunks
        .iter()
        .filter_map(|chunk| {
            chunk
                .as_str()
                .filter(|hash| is_safe_store_name(hash))
                .map(str::to_owned)
        })
        .collect();
    let intact = hashes.len() == chunks.len();
    (hashes, intact)
}

/// The `CURRENT` file points at the newest generation of a session.
fn current_generation(session_dir: &Path) -> Option<String> {
    let current = read_json_file(&session_dir.join(CURRENT_FILE)).ok()?;
    current.get("generation")?.as_str().map(str::to_owned)
}

/// Generation directories are zero-padded sequence numbers, so the maximum
/// file name is the latest generation.
fn latest_generation(generations: &Path) -> Option<String> {
    fs::read_dir(generations)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|ft| ft.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_safe_store_name(name))
        .max()
}

/// A chunk is a JSON array of history entries. A torn write on an active
/// session can leave a truncated final chunk — skip it instead of failing
/// the whole session.
fn read_chunk_file(path: &Path) -> Vec<Value> {
    read_chunk_file_checked(path).unwrap_or_default()
}

/// Like [`read_chunk_file`], but `None` when the chunk is unreadable or not a
/// JSON array, so a caller can tell a missing chunk from an empty one.
fn read_chunk_file_checked(path: &Path) -> Option<Vec<Value>> {
    if is_symlink(path) {
        return None;
    }
    let content = fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Value>(&content) {
        Ok(Value::Array(items)) => Some(items),
        _ => None,
    }
}

/// Convert a unified store into viewer messages.
///
/// The projection holds the complete conversation (it keeps every turn across
/// compactions), so it is preferred. Sessions without one fall back to the
/// checkpoint, which after a compaction only holds the summary and the turns
/// that followed it.
fn build_conversation(
    entries: &StoreEntries,
    session_id: &str,
    timestamp: &str,
) -> Vec<ClaudeMessage> {
    let mut messages = Vec::new();
    let mut counter = 0u64;
    if entries.projection.is_empty() {
        for entry in &entries.checkpoint {
            convert_checkpoint_entry(entry, session_id, timestamp, &mut counter, &mut messages);
        }
    } else {
        for entry in &entries.projection {
            convert_projection_entry(entry, session_id, timestamp, &mut counter, &mut messages);
        }
    }
    messages
}

/// Convert one checkpoint entry, dropping what Vibe itself did not receive
/// from the user.
///
/// After a compaction the checkpoint starts with entries tagged
/// `source: "injection"`: a preamble, the `<compaction_summary>` and a notice
/// about reduced items. They are model context, not user messages, so they are
/// dropped; the summary is kept as a compaction marker so the boundary stays
/// visible.
fn convert_checkpoint_entry(
    entry: &Value,
    session_id: &str,
    timestamp: &str,
    counter: &mut u64,
    out: &mut Vec<ClaudeMessage>,
) {
    if entry.get("source").and_then(Value::as_str) == Some("injection") {
        if let Some(summary) = entry
            .get("message")
            .and_then(|message| message.get("content"))
            .and_then(compaction_summary)
        {
            *counter += 1;
            let uuid = format!("{session_id}-{counter}");
            out.push(compaction_message(
                uuid,
                session_id,
                timestamp.to_string(),
                &format!("Context compacted\n\n{summary}"),
                "info",
                None,
            ));
        }
        return;
    }
    out.extend(convert_history_entry(entry, session_id, timestamp, counter));
}

/// The text of a `<compaction_summary>` block in message content.
fn compaction_summary(content: &Value) -> Option<String> {
    const OPEN: &str = "<compaction_summary>";
    const CLOSE: &str = "</compaction_summary>";
    content.as_array()?.iter().find_map(|block| {
        let text = block.get("text").and_then(Value::as_str)?;
        let start = text.find(OPEN)? + OPEN.len();
        let end = text[start..].find(CLOSE).map_or(text.len(), |i| start + i);
        Some(text[start..end].trim().to_string())
    })
}

/// A `compact_boundary` system message, the marker the other providers use for
/// a compaction.
fn compaction_message(
    uuid: String,
    session_id: &str,
    timestamp: String,
    text: &str,
    level: &str,
    metadata: Option<Value>,
) -> ClaudeMessage {
    let mut message = build_provider_message(
        PROVIDER_ID,
        uuid,
        session_id,
        timestamp,
        "system",
        None,
        Some(Value::String(text.to_string())),
        None,
    );
    message.subtype = Some("compact_boundary".to_string());
    message.level = Some(level.to_string());
    message.compact_metadata = metadata;
    message
}

/// Milliseconds since the epoch (projection `createdAt` / `updatedAt`) as an
/// RFC 3339 UTC timestamp.
fn millis_to_iso(millis: Option<i64>) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(millis?).map(|dt| dt.to_rfc3339())
}

/// Convert one public-projection entry into viewer messages.
///
/// Entries are flat and typed. `message` entries carry a user or assistant
/// turn, `reasoning` entries the model's thinking, `effect` entries a tool call
/// merged with its result (one call message plus one result message), and
/// `checkpoint` entries with `kind: "compaction"` mark a compaction. Other
/// entry types and checkpoint kinds are not conversation content.
fn convert_projection_entry(
    entry: &Value,
    session_id: &str,
    timestamp: &str,
    counter: &mut u64,
    out: &mut Vec<ClaudeMessage>,
) {
    let created = millis_to_iso(entry.get("createdAt").and_then(Value::as_i64))
        .unwrap_or_else(|| timestamp.to_string());
    let updated = millis_to_iso(entry.get("updatedAt").and_then(Value::as_i64))
        .unwrap_or_else(|| created.clone());
    let mut entry_uuid = || -> String {
        if let Some(id) = entry.get("id").and_then(Value::as_str) {
            id.to_string()
        } else {
            *counter += 1;
            format!("{session_id}-{counter}")
        }
    };

    match entry.get("type").and_then(Value::as_str) {
        Some("message") => {
            let role = match entry.get("role").and_then(Value::as_str) {
                Some(role @ ("user" | "assistant")) => role,
                _ => return,
            };
            let blocks = history_content_to_blocks(entry.get("content"));
            if blocks.as_array().is_some_and(Vec::is_empty) {
                return;
            }
            out.push(build_provider_message(
                PROVIDER_ID,
                entry_uuid(),
                session_id,
                created,
                role,
                Some(role),
                Some(blocks),
                None,
            ));
        }
        Some("reasoning") => {
            let text = entry
                .get("text")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    let summary = entry
                        .get("summary")
                        .and_then(Value::as_array)?
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n");
                    (!summary.is_empty()).then_some(summary)
                });
            let Some(thinking) = text else {
                return;
            };
            out.push(build_provider_message(
                PROVIDER_ID,
                entry_uuid(),
                session_id,
                created,
                "assistant",
                Some("assistant"),
                Some(json!([{ "type": "thinking", "thinking": thinking }])),
                None,
            ));
        }
        Some("effect") => {
            convert_effect_entry(entry, &entry_uuid(), session_id, created, updated, out);
        }
        Some("checkpoint") => {
            if entry.get("kind").and_then(Value::as_str) != Some("compaction")
                || entry.get("generationStatus").and_then(Value::as_str) != Some("completed")
            {
                return;
            }
            let text = entry
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Context compacted");
            let details = entry.get("details");
            let mut metadata = serde_json::Map::new();
            for key in ["trigger", "attempt", "summaryLength"] {
                if let Some(value) = details.and_then(|details| details.get(key)) {
                    metadata.insert(key.to_string(), value.clone());
                }
            }
            // A failed compaction (`details.error`) is flagged as a warning.
            let failed = details.is_some_and(|details| details.get("error").is_some());
            if failed {
                let warning = details
                    .and_then(|details| details.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or(text);
                metadata.insert("warning".to_string(), json!(warning));
            }
            out.push(compaction_message(
                entry_uuid(),
                session_id,
                created,
                text,
                if failed { "warning" } else { "info" },
                Some(Value::Object(metadata)),
            ));
        }
        _ => {}
    }
}

/// Convert an `effect` entry (a tool call merged with its result) into the
/// `tool_use` assistant message and, once the effect has settled, the
/// `tool_result` message.
///
/// The producer sets `state.display.success` to `false` for effects that
/// failed, were skipped or were cancelled; that is the structured failure
/// flag. A command that ran and exited non-zero still settles as a success.
fn convert_effect_entry(
    entry: &Value,
    uuid: &str,
    session_id: &str,
    created: String,
    updated: String,
    out: &mut Vec<ClaudeMessage>,
) {
    let detail = entry.get("detail");
    let state = entry.get("state");
    let tool_call_id = entry
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or(uuid);
    let raw_name = detail
        .and_then(|detail| detail.get("toolName"))
        .and_then(Value::as_str)
        .or_else(|| entry.get("title").and_then(Value::as_str))
        .unwrap_or("tool");
    // Local tools are namespaced `file_system.<tool>` in the projection but
    // the model (and the checkpoint) call them by their bare name.
    let name = raw_name.strip_prefix("file_system.").unwrap_or(raw_name);
    let input = detail
        .and_then(|detail| detail.get("input"))
        .cloned()
        .unwrap_or(Value::Null);

    out.push(build_provider_message(
        PROVIDER_ID,
        uuid.to_string(),
        session_id,
        created,
        "assistant",
        Some("assistant"),
        Some(json!([{
            "type": "tool_use",
            "id": tool_call_id,
            "name": name,
            "input": input,
        }])),
        None,
    ));

    let Some(state) = state else {
        return;
    };
    let status = state.get("status").and_then(Value::as_str);
    if !matches!(
        status,
        Some("completed" | "failed" | "skipped" | "cancelled")
    ) {
        return;
    }
    let is_error = state
        .get("display")
        .and_then(|display| display.get("success"))
        .and_then(Value::as_bool)
        == Some(false);
    let mut result = json!({
        "type": "tool_result",
        "tool_use_id": tool_call_id,
        "content": effect_result_text(state, status),
    });
    if is_error {
        result["is_error"] = Value::Bool(true);
    }
    out.push(build_provider_message(
        PROVIDER_ID,
        format!("{uuid}-result"),
        session_id,
        updated,
        "tool",
        Some("tool"),
        Some(json!([result])),
        None,
    ));
}

/// The text of a settled effect's result: the tool's text output, else its
/// structured output (the JSON the model receives), else the failure message
/// or the reason a call was skipped or cancelled.
fn effect_result_text(state: &Value, status: Option<&str>) -> String {
    if let Some(text) = state
        .get("outputText")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        return text.to_string();
    }
    let string_at = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_owned);
    match status {
        Some("completed") => {
            let output = state.get("output");
            output
                .and_then(|output| output.get("structured_content"))
                .filter(|value| !value.is_null())
                .map(Value::to_string)
                .or_else(|| {
                    history_text_content(output.and_then(|output| output.get("content")))
                        .as_str()
                        .map(str::to_owned)
                })
                .unwrap_or_default()
        }
        Some("failed") => string_at(state.get("error").and_then(|error| error.get("message")))
            .or_else(|| string_at(state.get("display").and_then(|d| d.get("message"))))
            .unwrap_or_default(),
        _ => string_at(state.get("reason")).unwrap_or_default(),
    }
}

/// Convert one unified-store history entry into a viewer message.
///
/// History entries wrap an OpenAI-style message
/// (`{ "message": { "role": ..., "content": [...] }, "source": "history" }`).
/// Tool results arrive as `role: "tool"` messages linked to their call by
/// `tool_call_id`. Entries carry no per-message id or timestamp, so messages
/// are numbered in conversation order and stamped with the session start.
fn convert_history_entry(
    entry: &Value,
    session_id: &str,
    timestamp: &str,
    counter: &mut u64,
) -> Option<ClaudeMessage> {
    let message = entry.get("message")?;
    let role = message.get("role").and_then(Value::as_str)?;
    let content = message.get("content");
    *counter += 1;
    let uuid = format!("{session_id}-{counter}");

    match role {
        "user" => Some(build_provider_message(
            PROVIDER_ID,
            uuid,
            session_id,
            timestamp.to_string(),
            "user",
            Some("user"),
            Some(history_content_to_blocks(content)),
            None,
        )),
        "assistant" => Some(build_provider_message(
            PROVIDER_ID,
            uuid,
            session_id,
            timestamp.to_string(),
            "assistant",
            Some("assistant"),
            Some(history_content_to_blocks(content)),
            None,
        )),
        "tool" => {
            let tool_call_id = message
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let is_error = message.get("outcome").and_then(Value::as_str) == Some("failure");
            let mut result = json!({
                "type": "tool_result",
                "tool_use_id": tool_call_id,
                "content": history_text_content(content),
            });
            if is_error {
                result["is_error"] = Value::Bool(true);
            }
            Some(build_provider_message(
                PROVIDER_ID,
                uuid,
                session_id,
                timestamp.to_string(),
                "tool",
                Some("tool"),
                Some(json!([result])),
                None,
            ))
        }
        _ => None,
    }
}

/// Map unified-store content blocks to viewer blocks: `text` passes through,
/// `reasoning` becomes a thinking block, `tool_call` becomes a `tool_use`
/// block, `image` and `resource` attachments are converted to the viewer's
/// native shapes. Unknown block types are kept as-is for forward
/// compatibility.
fn history_content_to_blocks(content: Option<&Value>) -> Value {
    if let Some(text) = content.and_then(Value::as_str) {
        return json!([{ "type": "text", "text": text }]);
    }
    let Some(items) = content.and_then(Value::as_array) else {
        return Value::Array(Vec::new());
    };

    let mut blocks = Vec::new();
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
            }
            Some("reasoning") => {
                let thinking = reasoning_text(item);
                if !thinking.is_empty() {
                    blocks.push(json!({ "type": "thinking", "thinking": thinking }));
                }
            }
            Some("tool_call") => blocks.push(convert_history_tool_call(item)),
            Some("image") => {
                if let Some(block) = convert_history_image(item) {
                    blocks.push(block);
                }
            }
            Some("resource") => {
                if let Some(block) = convert_history_resource(item) {
                    blocks.push(block);
                }
            }
            _ => blocks.push(item.clone()),
        }
    }
    Value::Array(blocks)
}

/// Vibe stores pasted images inline as
/// `{ "type": "image", "data": <base64>, "mimeType": ... }`; map to the
/// viewer's base64 image block shape.
fn convert_history_image(item: &Value) -> Option<Value> {
    let data = item.get("data").and_then(Value::as_str)?;
    let mime_type = item
        .get("mimeType")
        .and_then(Value::as_str)
        .or_else(|| {
            item.get("_meta")
                .and_then(|meta| meta.get("mistralai.vibe.harness/file-image-resource-link"))
                .and_then(|link| link.get("mimeType"))
                .and_then(Value::as_str)
        })
        .unwrap_or("image/png");
    Some(json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": mime_type,
            "data": data,
        }
    }))
}

/// Vibe attaches `@file` mentions as
/// `{ "type": "resource", "resource": { "text": ..., "uri": "file://..." } }`;
/// map to a plain-text document block so the viewer renders the file content
/// instead of an unknown-type warning.
fn convert_history_resource(item: &Value) -> Option<Value> {
    let resource = item.get("resource")?;
    let text = resource.get("text").and_then(Value::as_str)?;
    let title = resource
        .get("uri")
        .and_then(Value::as_str)
        .and_then(|uri| uri.strip_prefix("file://"))
        .and_then(|path| Path::new(path).file_name())
        .map(|name| name.to_string_lossy().to_string());
    let mut block = json!({
        "type": "document",
        "source": {
            "type": "text",
            "media_type": "text/plain",
            "data": text,
        }
    });
    if let Some(title) = title {
        block["title"] = Value::String(title);
    }
    Some(block)
}

/// Reasoning blocks nest their text in a content array
/// (`{ "type": "reasoning", "content": [{ "text": ... }] }`); accept a flat
/// `text` field too.
fn reasoning_text(item: &Value) -> String {
    if let Some(text) = item.get("text").and_then(Value::as_str) {
        return text.to_string();
    }
    item.get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

/// Map a Vibe `tool_call` content block to the viewer's `tool_use` block,
/// preferring the parsed `arguments.value` and falling back to `arguments.raw`.
fn convert_history_tool_call(call: &Value) -> Value {
    let arguments = call.get("arguments");
    let input = arguments
        .and_then(|args| args.get("value"))
        .cloned()
        .filter(|value| !value.is_null())
        .or_else(|| {
            arguments
                .and_then(|args| args.get("raw"))
                .and_then(Value::as_str)
                .and_then(|raw| serde_json::from_str(raw).ok())
        })
        .unwrap_or(Value::Null);

    json!({
        "type": "tool_use",
        "id": call.get("id").and_then(Value::as_str).unwrap_or(""),
        "name": call.get("name").and_then(Value::as_str).unwrap_or("tool"),
        "input": input,
    })
}

/// Flatten tool-result content blocks to the plain text the viewer renders.
fn history_text_content(content: Option<&Value>) -> Value {
    match content {
        Some(Value::String(text)) => Value::String(text.clone()),
        Some(Value::Array(items)) => {
            let text = items
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            Value::String(text)
        }
        other => other.cloned().unwrap_or(Value::Null),
    }
}

/// Per-project totals while scanning a Vibe base path.
#[derive(Debug, Default)]
struct ProjectAccumulator {
    session_count: usize,
    message_count: usize,
    last_modified: String,
    storage_type: Option<String>,
}

/// One discovered Vibe session, before it becomes a `ClaudeSession`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct SessionInfo {
    session_id: String,
    cwd: Option<String>,
    message_count: usize,
    first_message_time: String,
    last_message_time: String,
    last_modified: String,
    has_tool_use: bool,
    summary: Option<String>,
    is_renamed: bool,
    storage_type: String,
}

/// Summary facts extracted from a session's history.
#[derive(Debug, Default)]
struct HistorySummary {
    message_count: usize,
    has_tool_use: bool,
    first_user_text: Option<String>,
}

/// Read one session directory's metadata and history summary.
fn extract_session_info(session_dir: &Path) -> Option<SessionInfo> {
    super::summary_cache::read(
        PROVIDER_ID,
        session_dir,
        || store_version(session_dir),
        || read_session_info(session_dir),
    )
}

fn read_session_info(session_dir: &Path) -> Option<SessionInfo> {
    if is_symlink(session_dir) || !session_dir.is_dir() {
        return None;
    }

    let metadata_path = session_dir.join(METADATA_FILE);
    if is_symlink(&metadata_path) || !metadata_path.is_file() {
        return None;
    }

    let metadata = read_json_file(&metadata_path).ok()?;
    let session_id = metadata
        .get("session_id")
        .and_then(Value::as_str)?
        .to_string();
    let cwd = metadata
        .get("environment")
        .and_then(|env| env.get("working_directory"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let title = metadata
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(ToOwned::to_owned);
    let is_renamed = metadata
        .get("title_source")
        .and_then(Value::as_str)
        .is_some_and(|source| source == "manual");
    let start_time = metadata
        .get("start_time")
        .and_then(Value::as_str)
        .map(normalize_timestamp)
        .unwrap_or_default();
    let end_time = metadata
        .get("end_time")
        .and_then(Value::as_str)
        .map(normalize_timestamp)
        .unwrap_or_else(|| start_time.clone());

    let (summary, storage_type, last_modified) = if session_dir.join(CHUNKS_DIR).is_dir() {
        let entries = load_store_entries(session_dir);
        let messages = build_conversation(&entries, &session_id, &start_time);
        let summary = summarize_messages(&messages);
        let last_modified = if end_time.is_empty() {
            file_modified_iso(&metadata_path).unwrap_or_default()
        } else {
            end_time.clone()
        };
        (summary, "json", last_modified)
    } else {
        let messages_path = session_dir.join(MESSAGES_FILE);
        if is_symlink(&messages_path) || !messages_path.is_file() {
            return None;
        }
        let values = read_jsonl_values(&messages_path).ok()?;
        let summary = summarize_transcript_values(&values);
        let last_modified = if end_time.is_empty() {
            file_modified_iso(&messages_path).unwrap_or_default()
        } else {
            end_time.clone()
        };
        (summary, "jsonl", last_modified)
    };

    if summary.message_count == 0 {
        return None;
    }

    Some(SessionInfo {
        session_id,
        cwd,
        message_count: summary.message_count,
        first_message_time: start_time.clone(),
        last_message_time: end_time,
        last_modified,
        has_tool_use: summary.has_tool_use,
        summary: title.or(summary.first_user_text),
        is_renamed,
        storage_type: storage_type.to_owned(),
    })
}

/// Summarize converted messages: message count, tool usage and the first user
/// text (used as a fallback session summary).
fn summarize_messages(messages: &[ClaudeMessage]) -> HistorySummary {
    let mut summary = HistorySummary {
        message_count: messages.len(),
        ..HistorySummary::default()
    };

    for message in messages {
        let blocks = message.content.as_ref().and_then(Value::as_array);
        if message.message_type == "tool"
            || blocks.is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
            })
        {
            summary.has_tool_use = true;
        }
        if message.message_type == "user" && summary.first_user_text.is_none() {
            summary.first_user_text = blocks
                .and_then(|blocks| {
                    blocks
                        .iter()
                        .find_map(|block| block.get("text").and_then(Value::as_str))
                })
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(|text| truncate_chars(text, 200));
        }
    }

    summary
}

/// Summarize legacy `messages.jsonl` records.
fn summarize_transcript_values(values: &[Value]) -> HistorySummary {
    let mut summary = HistorySummary::default();

    for value in values {
        let role = value.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "system" {
            continue;
        }
        if matches!(role, "user" | "assistant" | "tool") {
            summary.message_count += 1;
        }
        if role == "tool"
            || value
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|calls| !calls.is_empty())
        {
            summary.has_tool_use = true;
        }
        if role == "user" && summary.first_user_text.is_none() {
            summary.first_user_text = extract_content_summary(value);
        }
    }

    summary
}

fn convert_message(
    value: &Value,
    role: &str,
    session_id: &str,
    timestamp: &str,
    counter: &mut u64,
    session_dir: &Path,
) -> Option<ClaudeMessage> {
    *counter += 1;
    let uuid = value
        .get("message_id")
        .or_else(|| value.get("id"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("{session_id}-{counter}"));

    match role {
        "user" => {
            let mut blocks = content_to_blocks(value.get("content"));
            if let Some(arr) = blocks.as_array_mut() {
                arr.extend(image_blocks(value, session_dir));
            }
            Some(build_provider_message(
                PROVIDER_ID,
                uuid,
                session_id,
                timestamp.to_string(),
                "user",
                Some("user"),
                Some(blocks),
                None,
            ))
        }
        "assistant" => {
            let mut blocks = content_to_blocks(value.get("content"));
            if let Some(arr) = blocks.as_array_mut() {
                arr.extend(image_blocks(value, session_dir));
            }
            if let Some(reasoning) = value
                .get("reasoning_content")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
            {
                if let Some(arr) = blocks.as_array_mut() {
                    arr.insert(
                        0,
                        json!({
                            "type": "thinking",
                            "thinking": reasoning
                        }),
                    );
                }
            }
            if let Some(calls) = value.get("tool_calls").and_then(Value::as_array) {
                if let Some(arr) = blocks.as_array_mut() {
                    for call in calls {
                        arr.push(convert_tool_call(call));
                    }
                }
            }
            Some(build_provider_message(
                PROVIDER_ID,
                uuid,
                session_id,
                timestamp.to_string(),
                "assistant",
                Some("assistant"),
                Some(blocks),
                None,
            ))
        }
        "tool" => Some(build_provider_message(
            PROVIDER_ID,
            uuid,
            session_id,
            timestamp.to_string(),
            "tool",
            Some("tool"),
            Some(json!([{
                "type": "tool_result",
                "tool_use_id": value.get("tool_call_id").and_then(Value::as_str).unwrap_or(""),
                "content": value.get("content").cloned().unwrap_or(Value::Null)
            }])),
            None,
        )),
        _ => None,
    }
}

/// Convert a Vibe message's `images` attachments into viewer image blocks.
///
/// Upstream persists pasted/attached images either inline
/// (`source: {kind: "inline", data: <base64>}`) or as a snapshot file inside
/// the session directory (`source: {kind: "file", path}`); older transcripts
/// use a flat `{data}` / `{path}` shape. File sources are read from disk only
/// when they resolve inside the session directory — everything else is
/// skipped rather than erroring the message.
fn image_blocks(value: &Value, session_dir: &Path) -> Vec<Value> {
    let Some(images) = value.get("images").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut blocks = Vec::new();
    for image in images {
        let mime_type = image
            .get("mime_type")
            .and_then(Value::as_str)
            .unwrap_or("image/png");
        let source = image.get("source");

        let inline_data = source
            .filter(|s| s.get("kind").and_then(Value::as_str) == Some("inline"))
            .and_then(|s| s.get("data"))
            .or_else(|| image.get("data"))
            .and_then(Value::as_str);
        let file_path = source
            .filter(|s| s.get("kind").and_then(Value::as_str) == Some("file"))
            .and_then(|s| s.get("path"))
            .or_else(|| image.get("path"))
            .and_then(Value::as_str);

        let data = if let Some(data) = inline_data {
            Some(data.to_string())
        } else {
            file_path.and_then(|path| read_session_image(session_dir, Path::new(path)))
        };

        if let Some(data) = data {
            blocks.push(json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": mime_type,
                    "data": data
                }
            }));
        }
    }
    blocks
}

/// Sanity cap for snapshot files read back into memory; upstream rejects
/// anything larger at capture time.
const MAX_IMAGE_SNAPSHOT_BYTES: u64 = 10 * 1024 * 1024;

/// Read an image snapshot, base64-encoded, only when the (possibly relative)
/// path resolves inside the session directory and is not a symlink.
fn read_session_image(session_dir: &Path, path: &Path) -> Option<String> {
    use base64::Engine as _;

    let canonical_dir = session_dir.canonicalize().ok()?;
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        canonical_dir.join(path)
    };
    if fs::symlink_metadata(&candidate)
        .ok()?
        .file_type()
        .is_symlink()
    {
        return None;
    }
    let canonical = candidate.canonicalize().ok()?;
    if !canonical.starts_with(&canonical_dir) {
        return None;
    }
    if fs::metadata(&canonical).ok()?.len() > MAX_IMAGE_SNAPSHOT_BYTES {
        return None;
    }
    let bytes = fs::read(&canonical).ok()?;
    Some(base64::engine::general_purpose::STANDARD.encode(bytes))
}

fn content_to_blocks(content: Option<&Value>) -> Value {
    match content {
        Some(Value::Array(items)) => {
            Value::Array(items.iter().map(normalize_content_block).collect())
        }
        Some(Value::String(text)) => json!([{ "type": "text", "text": text }]),
        Some(Value::Null) | None => Value::Array(Vec::new()),
        Some(other) => json!([{ "type": "text", "text": other.to_string() }]),
    }
}

fn normalize_content_block(item: &Value) -> Value {
    if item.get("type").and_then(Value::as_str) == Some("think") {
        return json!({
            "type": "thinking",
            "thinking": item.get("think").and_then(Value::as_str).unwrap_or("")
        });
    }

    item.clone()
}

fn convert_tool_call(call: &Value) -> Value {
    let function = call.get("function").unwrap_or(&Value::Null);
    let name = function
        .get("name")
        .or_else(|| call.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let input = function
        .get("arguments")
        .or_else(|| call.get("arguments"))
        .cloned()
        .unwrap_or(Value::Null);

    json!({
        "type": "tool_use",
        "id": call.get("id").and_then(Value::as_str).unwrap_or(""),
        "name": name,
        "input": normalize_tool_input(input)
    })
}

fn normalize_tool_input(input: Value) -> Value {
    if let Some(s) = input.as_str() {
        serde_json::from_str(s).unwrap_or_else(|_| json!({"input": s }))
    } else {
        input
    }
}

fn extract_content_summary(value: &Value) -> Option<String> {
    let content = value.get("content")?;
    let text = if let Some(text) = content.as_str() {
        text.to_string()
    } else {
        content
            .as_array()?
            .iter()
            .find_map(|item| item.get("text").and_then(Value::as_str))
            .unwrap_or("")
            .to_string()
    };

    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(truncate_chars(trimmed, 200))
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}...", &text[..idx]),
        None => text.to_string(),
    }
}

fn normalize_timestamp(raw: &str) -> String {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc).to_rfc3339())
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f")
                .map(|dt| dt.and_utc().to_rfc3339())
        })
        .unwrap_or_else(|_| raw.to_string())
}

fn read_json_file(path: &Path) -> Result<Value, String> {
    if is_symlink(path) {
        return Err("Refusing to read symlinked Vibe JSON file".to_string());
    }
    let content = fs::read_to_string(path).map_err(|e| format!("Failed to read JSON file: {e}"))?;
    serde_json::from_str(&content).map_err(|e| format!("Failed to parse JSON file: {e}"))
}

fn read_jsonl_values(path: &Path) -> Result<Vec<Value>, String> {
    if is_symlink(path) {
        return Err("Refusing to read symlinked Vibe JSONL file".to_string());
    }
    let content =
        fs::read_to_string(path).map_err(|e| format!("Failed to read JSONL file: {e}"))?;
    let mut values = Vec::new();
    for line in content.lines().filter(|line| !line.trim().is_empty()) {
        if let Ok(value) = serde_json::from_str::<Value>(line) {
            values.push(value);
        }
    }
    Ok(values)
}

fn file_modified_iso(path: &Path) -> Option<String> {
    fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .map(|time| {
            let dt: DateTime<Utc> = time.into();
            dt.to_rfc3339()
        })
}

fn validate_session_dir(base_path: &str, session_path: &str) -> Result<PathBuf, String> {
    let session_dir = Path::new(session_path);
    if !session_dir.is_absolute() {
        return Err("Vibe session path must be absolute".to_string());
    }
    if is_symlink(session_dir) || !session_dir.is_dir() {
        return Err("Vibe session path is not a directory".to_string());
    }

    let sessions_root = Path::new(base_path).join(SESSIONS_DIR);
    let canonical_root = sessions_root
        .canonicalize()
        .map_err(|e| format!("Failed to resolve Vibe sessions root: {e}"))?;
    let canonical_session = session_dir
        .canonicalize()
        .map_err(|e| format!("Failed to resolve Vibe session path: {e}"))?;
    if !canonical_session.starts_with(&canonical_root) {
        return Err("Vibe session path is outside Vibe sessions directory".to_string());
    }

    Ok(canonical_session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Build a legacy `messages.jsonl` session fixture with metadata.
    fn write_fixture(base: &Path) -> (String, String) {
        let session_dir = base.join("logs/session/session_20260202_120000_abc123");
        fs::create_dir_all(&session_dir).expect("create session dir");

        let cwd = "/tmp/vibe-demo";
        let metadata = json!({
            "session_id": "full-session-id-abc123",
            "start_time": "2026-02-02T12:00:00+00:00",
            "end_time": "2026-02-02T12:05:00+00:00",
            "environment": { "working_directory": cwd },
            "title": "Fix Vibe provider",
            "title_source": "manual",
            "stats": {
                "session_prompt_tokens": 120,
                "session_completion_tokens": 45
            }
        });
        fs::write(
            session_dir.join(METADATA_FILE),
            serde_json::to_string_pretty(&metadata).unwrap(),
        )
        .expect("write metadata");

        let messages = [
            json!({
                "role": "user",
                "content": "Add Mistral Vibe support",
                "message_id": "msg-1"
            }),
            json!({
                "role": "assistant",
                "content": "I'll inspect the provider registry.",
                "reasoning_content": "The registry must list the Vibe provider.",
                "message_id": "msg-2",
                "tool_calls": [{
                    "id": "call-1",
                    "type": "function",
                    "function": {
                        "name": "read_file",
                        "arguments": "{\"path\":\"providers/mod.rs\"}"
                    }
                }]
            }),
            json!({
                "role": "tool",
                "tool_call_id": "call-1",
                "content": "mod vibe;",
                "message_id": "msg-3"
            }),
        ];
        let jsonl = messages
            .iter()
            .map(|line| serde_json::to_string(line).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(session_dir.join(MESSAGES_FILE), jsonl).expect("write messages");

        (cwd.to_string(), session_dir.to_string_lossy().to_string())
    }

    /// Build a unified session store fixture (`logs/session/unified/<id>/`)
    /// with two checkpoint chunks and a `CURRENT` pointer.
    fn write_unified_fixture(base: &Path) -> (String, String) {
        let session_dir = base.join("logs/session/unified/7abdeb96-ca90-7e2a-1257-a26093d8f6e9");
        let chunks_dir = session_dir.join(CHUNKS_DIR);
        let generation_dir = session_dir.join(GENERATIONS_DIR).join("0000000000000042");
        fs::create_dir_all(&chunks_dir).expect("create chunks dir");
        fs::create_dir_all(&generation_dir).expect("create generation dir");

        let cwd = "/tmp/vibe-unified-demo";
        let metadata = json!({
            "session_id": "7abdeb96-ca90-7e2a-1257-a26093d8f6e9",
            "start_time": "2026-10-24T10:00:00+00:00",
            "end_time": "2026-10-24T10:30:00+00:00",
            "environment": { "working_directory": cwd },
            "title": "Unified store session",
            "title_source": "auto",
        });
        fs::write(
            session_dir.join(METADATA_FILE),
            serde_json::to_string_pretty(&metadata).unwrap(),
        )
        .expect("write metadata");

        fs::write(
            session_dir.join(CURRENT_FILE),
            json!({
                "generation": "0000000000000042",
                "session_id": "7abdeb96-ca90-7e2a-1257-a26093d8f6e9",
                "store_format": "mistral.vibe.unified-session-store/v1",
            })
            .to_string(),
        )
        .expect("write CURRENT");

        let chunk_a = json!([
            {
                "message": {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "Lance le serveur en mode dev" },
                        { "type": "image", "data": "aW1hZ2U=", "mimeType": "image/png" },
                        {
                            "type": "resource",
                            "resource": {
                                "text": "contenu de dev.log",
                                "uri": "file:///tmp/vibe-unified-demo/dev.log"
                            }
                        }
                    ]
                },
                "source": "history",
                "turn_index": 0
            },
            {
                "message": {
                    "role": "assistant",
                    "content": [
                        { "type": "reasoning", "content": [{ "type": "text", "text": "Je reflechis au build" }] },
                        { "type": "text", "text": "Je regarde le justfile." }
                    ]
                },
                "source": "history",
                "turn_index": 0
            }
        ]);
        let chunk_b = json!([
            {
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_call",
                        "id": "call-1",
                        "name": "edit",
                        "arguments": {
                            "type": "json",
                            "raw": "{\"file_path\": \"src/math.js\", \"old_string\": \"\", \"new_string\": \"x\"}",
                            "value": { "file_path": "src/math.js", "old_string": "", "new_string": "x" }
                        }
                    }]
                },
                "source": "history",
                "turn_index": 0
            },
            {
                "message": {
                    "role": "tool",
                    "name": "edit",
                    "outcome": "failure",
                    "tool_call_id": "call-1",
                    "content": [{ "type": "text", "text": "{\"result\":{\"type\":\"error\",\"error\":{\"name\":\"InvalidToolCall\",\"message\":\"tool arguments do not satisfy the declared input schema: at /old_string: \\\"\\\" is shorter than 1 character\"}}}" }]
                },
                "source": "history",
                "turn_index": 0
            }
        ]);
        fs::write(chunks_dir.join("aaa.json"), chunk_a.to_string()).expect("write chunk a");
        fs::write(chunks_dir.join("bbb.json"), chunk_b.to_string()).expect("write chunk b");

        let manifest = json!({
            "manifest_version": 1,
            "generation": "0000000000000042",
            "checkpoint": { "chunks": ["aaa", "bbb"], "path": "checkpoint.json" },
            "projection_state": { "chunks": [] }
        });
        fs::write(
            generation_dir.join(MANIFEST_FILE),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .expect("write manifest");

        (cwd.to_string(), session_dir.to_string_lossy().to_string())
    }

    #[test]
    #[serial_test::serial]
    fn a_legacy_image_can_appear_after_a_page_was_loaded() {
        use crate::commands::multi_provider::window;
        let home = crate::test_utils::SandboxHome::new();
        let (_cwd, dir) = write_fixture(&home.path().join(".vibe"));
        let dir_path = Path::new(&dir);
        let record = json!({
            "role": "user",
            "content": "view this",
            "message_id": "snapshot",
            "images": [{"path": "image.png"}]
        });
        fs::write(dir_path.join(MESSAGES_FILE), record.to_string()).unwrap();
        let read = || {
            window::messages(PROVIDER_ID, &dir, 0).unwrap().messages[0]
                .content
                .as_ref()
                .unwrap()
                .to_string()
        };
        assert!(!read().contains("base64"));
        fs::write(dir_path.join("image.png"), b"hello").unwrap();
        assert!(read().contains("base64"));
        fs::remove_file(dir_path.join("image.png")).unwrap();
        assert!(!read().contains("base64"));
    }

    #[test]
    /// Legacy sessions group into one project by working directory.
    fn scan_projects_groups_sessions_by_working_directory() {
        let temp = TempDir::new().expect("temp dir");
        let (cwd, _) = write_fixture(temp.path());

        let projects = scan_projects_from_path(temp.path().to_str().unwrap()).expect("scan");
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].path, format!("{SCHEME}{cwd}"));
        assert_eq!(projects[0].session_count, 1);
        assert_eq!(projects[0].message_count, 3);
        assert_eq!(projects[0].provider.as_deref(), Some(PROVIDER_ID));
    }

    #[test]
    /// Search hits carry the scanned project path, so same-named working
    /// directories stay distinct (#672).
    fn search_hits_carry_scanned_project_path_for_same_named_cwds() {
        let temp = TempDir::new().expect("temp dir");
        for (dir, cwd) in [("sa", "/work/client-a/app"), ("sb", "/work/client-b/app")] {
            let session_dir = temp.path().join("logs/session").join(dir);
            fs::create_dir_all(&session_dir).expect("create session dir");
            let metadata = json!({
                "session_id": dir,
                "start_time": "2026-02-02T12:00:00+00:00",
                "environment": { "working_directory": cwd }
            });
            fs::write(session_dir.join(METADATA_FILE), metadata.to_string())
                .expect("write metadata");
            let line = json!({ "role": "user", "content": "needle", "message_id": "m1" });
            fs::write(session_dir.join(MESSAGES_FILE), line.to_string()).expect("write messages");
        }
        let base = temp.path().to_str().unwrap();

        let projects = scan_projects_from_path(base).expect("scan");
        let path_of = |cwd: &str| {
            projects
                .iter()
                .find(|p| p.actual_path == cwd)
                .map(|p| p.path.clone())
                .unwrap()
        };
        let a = path_of("/work/client-a/app");
        let b = path_of("/work/client-b/app");
        assert_ne!(a, b);

        let hits = search_from_base_path(base, "needle", 10).expect("search");
        assert_eq!(hits.len(), 2);
        for hit in &hits {
            let expected = if hit.session_id == "sa" { &a } else { &b };
            assert_eq!(hit.project_path.as_ref(), Some(expected));
        }
    }

    #[test]
    /// Legacy transcripts parse into sessions and viewer messages.
    fn load_sessions_and_messages_parse_openai_format() {
        let temp = TempDir::new().expect("temp dir");
        let (cwd, session_dir) = write_fixture(temp.path());
        let base = temp.path().to_str().unwrap();
        let project_path = format!("{SCHEME}{cwd}");

        let sessions =
            load_sessions_from_base_path(base, &project_path, false).expect("load sessions");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].summary.as_deref(), Some("Fix Vibe provider"));
        assert!(sessions[0].is_renamed);
        assert!(sessions[0].has_tool_use);

        let messages = load_messages_from_base_path(base, &session_dir).expect("load messages");
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].message_type, "user");
        assert_eq!(messages[1].message_type, "assistant");
        assert_eq!(messages[1].content.as_ref().unwrap()[0]["type"], "thinking");
        assert_eq!(messages[2].message_type, "tool");
    }

    #[test]
    /// Unified sessions group into one project by working directory.
    fn scan_projects_groups_unified_sessions_by_working_directory() {
        let temp = TempDir::new().expect("temp dir");
        let (cwd, _) = write_unified_fixture(temp.path());

        let projects = scan_projects_from_path(temp.path().to_str().unwrap()).expect("scan");
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].path, format!("{SCHEME}{cwd}"));
        assert_eq!(projects[0].session_count, 1);
        assert_eq!(projects[0].message_count, 4);
        assert_eq!(projects[0].provider.as_deref(), Some(PROVIDER_ID));
    }

    #[test]
    /// A unified store parses into a session and its checkpoint-ordered messages.
    fn load_sessions_and_messages_parse_unified_store() {
        let temp = TempDir::new().expect("temp dir");
        let (cwd, session_dir) = write_unified_fixture(temp.path());
        let base = temp.path().to_str().unwrap();
        let project_path = format!("{SCHEME}{cwd}");

        let sessions =
            load_sessions_from_base_path(base, &project_path, false).expect("load sessions");
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].summary.as_deref(),
            Some("Unified store session")
        );
        assert!(!sessions[0].is_renamed);
        assert!(sessions[0].has_tool_use);
        assert_eq!(sessions[0].message_count, 4);
        assert_eq!(sessions[0].storage_type.as_deref(), Some("json"));

        let messages = load_messages_from_base_path(base, &session_dir).expect("load messages");
        assert_eq!(messages.len(), 4);

        assert_eq!(messages[0].message_type, "user");
        let user_blocks = messages[0].content.as_ref().unwrap().as_array().unwrap();
        assert_eq!(user_blocks[0]["text"], "Lance le serveur en mode dev");
        // Pasted images map to the viewer's base64 image block shape.
        assert_eq!(user_blocks[1]["type"], "image");
        assert_eq!(user_blocks[1]["source"]["media_type"], "image/png");
        assert_eq!(user_blocks[1]["source"]["data"], "aW1hZ2U=");
        // `@file` attachments map to a plain-text document block.
        assert_eq!(user_blocks[2]["type"], "document");
        assert_eq!(user_blocks[2]["title"], "dev.log");
        assert_eq!(user_blocks[2]["source"]["data"], "contenu de dev.log");

        assert_eq!(messages[1].message_type, "assistant");
        let blocks = messages[1].content.as_ref().unwrap().as_array().unwrap();
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["thinking"], "Je reflechis au build");
        assert_eq!(blocks[1]["type"], "text");

        assert_eq!(messages[2].message_type, "assistant");
        let tool_use = &messages[2].content.as_ref().unwrap()[0];
        assert_eq!(tool_use["type"], "tool_use");
        assert_eq!(tool_use["id"], "call-1");
        assert_eq!(tool_use["name"], "edit");
        assert_eq!(
            tool_use["input"],
            json!({ "file_path": "src/math.js", "old_string": "", "new_string": "x" })
        );

        assert_eq!(messages[3].message_type, "tool");
        let result = &messages[3].content.as_ref().unwrap()[0];
        assert_eq!(result["type"], "tool_result");
        assert_eq!(result["tool_use_id"], "call-1");
        assert!(result["content"]
            .as_str()
            .unwrap()
            .contains("InvalidToolCall"));
        assert_eq!(result["is_error"], Value::Bool(true));
    }

    #[test]
    /// Without a readable manifest (crashed or in-progress session), every
    /// chunk is read in modification-time order.
    fn load_messages_unified_falls_back_to_all_chunks_without_manifest() {
        let temp = TempDir::new().expect("temp dir");
        let (_cwd, session_dir) = write_unified_fixture(temp.path());
        let session_dir = PathBuf::from(&session_dir);
        let base = temp.path().to_str().unwrap();

        fs::remove_file(session_dir.join(CURRENT_FILE)).expect("remove CURRENT");
        fs::remove_file(
            session_dir
                .join(GENERATIONS_DIR)
                .join("0000000000000042")
                .join(MANIFEST_FILE),
        )
        .expect("remove manifest");
        // Order must follow mtime, not the file name or `read_dir` order: the
        // first chunk is renamed to sort after the second and given the older
        // mtime explicitly (back-to-back writes can share an mtime on Linux).
        let chunks_dir = session_dir.join(CHUNKS_DIR);
        let first = chunks_dir.join("zzz.json");
        fs::rename(chunks_dir.join("aaa.json"), &first).expect("rename chunk a");
        let older = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        let set_mtime = |path: &Path, time: std::time::SystemTime| {
            fs::File::options()
                .write(true)
                .open(path)
                .and_then(|file| file.set_modified(time))
                .expect("set chunk mtime");
        };
        set_mtime(&first, older);
        set_mtime(
            &chunks_dir.join("bbb.json"),
            older + std::time::Duration::from_secs(10),
        );

        let messages = load_messages_from_base_path(base, session_dir.to_str().unwrap())
            .expect("load messages");
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].message_type, "user");
        assert_eq!(messages[3].message_type, "tool");
    }

    #[test]
    /// Without a manifest, chunks sharing an mtime are read in file-name order,
    /// independent of the filesystem's `read_dir` order.
    fn load_messages_unified_fallback_breaks_mtime_ties_by_name() {
        let temp = TempDir::new().expect("temp dir");
        let (_cwd, session_dir) = write_unified_fixture(temp.path());
        let session_dir = PathBuf::from(&session_dir);
        let base = temp.path().to_str().unwrap();

        fs::remove_file(session_dir.join(CURRENT_FILE)).expect("remove CURRENT");
        fs::remove_dir_all(session_dir.join(GENERATIONS_DIR)).expect("remove generations");
        let same = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        for name in ["aaa.json", "bbb.json"] {
            fs::File::options()
                .write(true)
                .open(session_dir.join(CHUNKS_DIR).join(name))
                .and_then(|file| file.set_modified(same))
                .expect("set chunk mtime");
        }

        let messages = load_messages_from_base_path(base, session_dir.to_str().unwrap())
            .expect("load messages");
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].message_type, "user");
        assert_eq!(messages[3].message_type, "tool");
    }

    #[test]
    /// A session directory without any message content is not surfaced.
    fn unified_session_without_messages_is_skipped() {
        let temp = TempDir::new().expect("temp dir");
        let session_dir = temp.path().join("logs/session/unified/empty-session");
        fs::create_dir_all(&session_dir).expect("create session dir");
        fs::write(
            session_dir.join(METADATA_FILE),
            json!({
                "session_id": "empty-session",
                "start_time": "2026-10-24T10:00:00+00:00",
                "environment": { "working_directory": "/tmp/vibe-empty" },
            })
            .to_string(),
        )
        .expect("write metadata");

        let projects = scan_projects_from_path(temp.path().to_str().unwrap()).expect("scan");
        assert!(projects.is_empty());
    }

    #[test]
    /// `CURRENT` wins over the lexicographically-latest generation directory.
    fn unified_store_prefers_current_generation() {
        let temp = TempDir::new().expect("temp dir");
        let (_cwd, session_dir) = write_unified_fixture(temp.path());
        let session_dir = PathBuf::from(&session_dir);
        let base = temp.path().to_str().unwrap();

        // An older generation that only knows the first chunk.
        let old_dir = session_dir.join(GENERATIONS_DIR).join("0000000000000007");
        fs::create_dir_all(&old_dir).expect("create old generation");
        fs::write(
            old_dir.join(MANIFEST_FILE),
            json!({
                "manifest_version": 1,
                "generation": "0000000000000007",
                "checkpoint": { "chunks": ["aaa"], "path": "checkpoint.json" },
            })
            .to_string(),
        )
        .expect("write old manifest");

        let messages = load_messages_from_base_path(base, session_dir.to_str().unwrap())
            .expect("load messages");
        assert_eq!(
            messages.len(),
            4,
            "CURRENT points at generation 42 which lists both chunks"
        );
    }

    #[test]
    #[serial_test::serial]
    /// `VIBE_HOME` overrides the default `~/.vibe` base path.
    fn get_base_path_honors_vibe_home() {
        let temp = TempDir::new().expect("temp dir");
        let vibe_home = temp.path().join(".vibe");
        fs::create_dir_all(&vibe_home).expect("create vibe home");

        let original = std::env::var("VIBE_HOME").ok();
        std::env::set_var("VIBE_HOME", &vibe_home);
        let detected = get_base_path().expect("detect vibe home");
        if let Some(value) = original {
            std::env::set_var("VIBE_HOME", value);
        } else {
            std::env::remove_var("VIBE_HOME");
        }

        assert_eq!(
            PathBuf::from(detected),
            vibe_home.canonicalize().unwrap_or(vibe_home)
        );
    }

    #[test]
    /// A corrupt line in messages.jsonl must be skipped, not fail the load —
    /// crashed Vibe sessions can leave a truncated final line.
    fn load_messages_skips_malformed_jsonl_lines() {
        let temp = TempDir::new().expect("temp dir");
        let (_cwd, session_dir) = write_fixture(temp.path());
        let base = temp.path().to_string_lossy().to_string();

        let messages_path = Path::new(&session_dir).join(MESSAGES_FILE);
        let mut content = fs::read_to_string(&messages_path).expect("read messages");
        content.push('\n'); // fixture jsonl has no trailing newline
        content.push_str("{ this is not json\n");
        content.push_str(
            "{\"role\":\"user\",\"content\":\"after corrupt line\",\"message_id\":\"msg-4\"}\n",
        );
        fs::write(&messages_path, content).expect("write messages");

        let messages = load_messages_from_base_path(&base, &session_dir).expect("load messages");
        assert_eq!(
            messages.len(),
            4,
            "corrupt line skipped, valid lines before and after kept"
        );
    }

    #[test]
    /// A torn final chunk (truncated JSON while the session is still being
    /// written) is skipped without failing the whole session load.
    fn load_messages_unified_skips_torn_chunk() {
        let temp = TempDir::new().expect("temp dir");
        let (_cwd, session_dir) = write_unified_fixture(temp.path());
        let session_dir = PathBuf::from(&session_dir);
        let base = temp.path().to_str().unwrap();

        fs::write(
            session_dir.join(CHUNKS_DIR).join("ccc.json"),
            "[{\"message\": {\"role\": \"user\", \"content\": [{\"type\": \"te",
        )
        .expect("write torn chunk");
        // The torn chunk is not referenced by the manifest, so the manifest
        // path is unaffected; force the mtime fallback to prove it is skipped.
        fs::remove_file(session_dir.join(CURRENT_FILE)).expect("remove CURRENT");
        fs::remove_file(
            session_dir
                .join(GENERATIONS_DIR)
                .join("0000000000000042")
                .join(MANIFEST_FILE),
        )
        .expect("remove manifest");

        let messages = load_messages_from_base_path(base, session_dir.to_str().unwrap())
            .expect("load messages");
        assert_eq!(messages.len(), 4, "torn chunk skipped, valid chunks kept");
    }

    #[cfg(unix)]
    #[test]
    /// A symlinked session directory must be rejected by the path guard.
    fn load_messages_rejects_symlinked_session_dir() {
        use std::os::unix::fs as unix_fs;

        let temp = TempDir::new().expect("temp dir");
        let (_cwd, session_dir) = write_fixture(temp.path());
        let base = temp.path().to_string_lossy().to_string();

        // Symlink target is itself a VALID session dir in a foreign root, so a
        // rejection can only come from the path guard, not from missing files.
        let outside = TempDir::new().expect("outside dir");
        let (_ocwd, outside_session) = write_fixture(outside.path());
        let link = temp
            .path()
            .join("logs/session/session_20260202_130000_link");
        unix_fs::symlink(Path::new(&outside_session), &link).expect("create symlink");

        load_messages_from_base_path(&base, &link.to_string_lossy())
            .expect_err("symlinked session dir must be rejected");

        // The real session still loads fine alongside the rejected link.
        assert!(load_messages_from_base_path(&base, &session_dir).is_ok());
    }

    #[cfg(unix)]
    #[test]
    /// A symlinked session directory must be rejected by the path guard, in
    /// the unified layout too.
    fn load_messages_unified_rejects_symlinked_session_dir() {
        use std::os::unix::fs as unix_fs;

        let temp = TempDir::new().expect("temp dir");
        let (_cwd, session_dir) = write_unified_fixture(temp.path());
        let base = temp.path().to_string_lossy().to_string();

        let outside = TempDir::new().expect("outside dir");
        let (_ocwd, outside_session) = write_unified_fixture(outside.path());
        let link = temp.path().join("logs/session/unified/linked-session");
        unix_fs::symlink(Path::new(&outside_session), &link).expect("create symlink");

        load_messages_from_base_path(&base, &link.to_string_lossy())
            .expect_err("symlinked session dir must be rejected");

        assert!(load_messages_from_base_path(&base, &session_dir).is_ok());
    }

    #[test]
    /// Pasted/attached images render: inline sources decode from the record,
    /// file sources are read from the session directory, and paths escaping
    /// the session dir are skipped (issue #438 follow-up).
    fn load_messages_renders_image_attachments() {
        use base64::Engine as _;

        let temp = TempDir::new().expect("temp dir");
        let (_cwd, session_dir) = write_fixture(temp.path());
        let base = temp.path().to_string_lossy().to_string();

        let png_bytes: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        fs::write(Path::new(&session_dir).join("img_1.png"), png_bytes).expect("write snapshot");

        let inline_b64 = base64::engine::general_purpose::STANDARD.encode(b"inline-bytes");
        let record = json!({
            "role": "user",
            "content": "look at these",
            "message_id": "msg-img",
            "images": [
                { "source": { "kind": "inline", "data": inline_b64 }, "alias": "a", "mime_type": "image/jpeg" },
                { "source": { "kind": "file", "path": "img_1.png" }, "alias": "b", "mime_type": "image/png" },
                { "source": { "kind": "file", "path": "../outside.png" }, "alias": "c", "mime_type": "image/png" },
                { "path": "img_1.png", "alias": "legacy-flat", "mime_type": "image/png" }
            ]
        });
        let messages_path = Path::new(&session_dir).join(MESSAGES_FILE);
        let mut content = fs::read_to_string(&messages_path).expect("read messages");
        content.push('\n');
        content.push_str(&record.to_string());
        content.push('\n');
        fs::write(&messages_path, content).expect("write messages");

        let messages = load_messages_from_base_path(&base, &session_dir).expect("load messages");
        let with_images = messages
            .iter()
            .find(|m| m.uuid == "msg-img")
            .expect("image message present");
        let blocks = with_images.content.as_ref().expect("content blocks");
        let image_blocks: Vec<_> = blocks
            .as_array()
            .expect("array")
            .iter()
            .filter(|b| b["type"] == "image")
            .collect();

        // inline + in-dir file + legacy flat = 3; the escaping path is skipped.
        assert_eq!(image_blocks.len(), 3);
        assert_eq!(image_blocks[0]["source"]["media_type"], "image/jpeg");
        assert_eq!(image_blocks[0]["source"]["data"], json!(inline_b64));
        let expected_png = base64::engine::general_purpose::STANDARD.encode(png_bytes);
        assert_eq!(image_blocks[1]["source"]["data"], json!(expected_png));
    }

    #[test]
    /// Store names are single path components; separators, `..`, empty and
    /// absolute names are rejected.
    fn safe_store_name_rejects_path_components() {
        assert!(is_safe_store_name("aaa"));
        assert!(is_safe_store_name("0000000000000042"));
        assert!(is_safe_store_name("abc-DEF_123"));
        assert!(!is_safe_store_name(""));
        assert!(!is_safe_store_name(".."));
        assert!(!is_safe_store_name("../aaa"));
        assert!(!is_safe_store_name("aaa/bbb"));
        assert!(!is_safe_store_name("/etc/passwd"));
        assert!(!is_safe_store_name("aaa.json"));
        assert!(!is_safe_store_name("a\\b"));
    }

    #[test]
    /// A chunk hash from a manifest must be a single path component: a
    /// malformed store cannot point the reader at files outside `chunks/`.
    fn unified_store_rejects_traversal_chunk_hash() {
        let temp = TempDir::new().expect("temp dir");
        let session_dir = temp
            .path()
            .join("logs/session/unified/session-traversal-chunk");
        let chunks_dir = session_dir.join(CHUNKS_DIR);
        let generation_dir = session_dir.join(GENERATIONS_DIR).join("0000000000000001");
        fs::create_dir_all(&chunks_dir).expect("create chunks dir");
        fs::create_dir_all(&generation_dir).expect("create generation dir");
        fs::write(
            session_dir.join(METADATA_FILE),
            json!({ "environment": { "working_directory": "/tmp/vibe-traversal" } }).to_string(),
        )
        .expect("write metadata");
        fs::write(
            session_dir.join(CURRENT_FILE),
            json!({ "generation": "0000000000000001" }).to_string(),
        )
        .expect("write CURRENT");
        // The traversal target sits inside the session but outside `chunks/`.
        fs::write(
            session_dir.join("evil.json"),
            json!([{ "message": { "role": "user", "content": "from outside chunks" }, "source": "history" }])
                .to_string(),
        )
        .expect("write outside chunk");
        fs::write(
            chunks_dir.join("aaa.json"),
            json!([{ "message": { "role": "user", "content": "from chunks" }, "source": "history" }])
                .to_string(),
        )
        .expect("write chunk");
        fs::write(
            generation_dir.join(MANIFEST_FILE),
            json!({ "checkpoint": { "chunks": ["../evil", "aaa"] } }).to_string(),
        )
        .expect("write manifest");

        let entries = load_store_entries(&session_dir).checkpoint;
        assert_eq!(entries.len(), 1, "only the in-store chunk is read");
        assert_eq!(entries[0]["message"]["content"], json!("from chunks"));
    }

    #[test]
    /// A `CURRENT` generation name must be a single path component: a
    /// malformed store cannot point the reader at a manifest outside
    /// `generations/`.
    fn unified_store_rejects_traversal_generation_name() {
        let temp = TempDir::new().expect("temp dir");
        let session_dir = temp
            .path()
            .join("logs/session/unified/session-traversal-gen");
        let chunks_dir = session_dir.join(CHUNKS_DIR);
        let generation_dir = session_dir.join(GENERATIONS_DIR).join("0000000000000001");
        let escape_dir = session_dir.join("escape");
        fs::create_dir_all(&chunks_dir).expect("create chunks dir");
        fs::create_dir_all(&generation_dir).expect("create generation dir");
        fs::create_dir_all(&escape_dir).expect("create escape dir");
        fs::write(
            session_dir.join(METADATA_FILE),
            json!({ "environment": { "working_directory": "/tmp/vibe-traversal" } }).to_string(),
        )
        .expect("write metadata");
        // `generations/../escape` resolves to `session_dir/escape`.
        fs::write(
            session_dir.join(CURRENT_FILE),
            json!({ "generation": "../escape" }).to_string(),
        )
        .expect("write CURRENT");
        fs::write(
            chunks_dir.join("aaa.json"),
            json!([{ "message": { "role": "user", "content": "from gen 1" }, "source": "history" }])
                .to_string(),
        )
        .expect("write chunk a");
        fs::write(
            chunks_dir.join("bbb.json"),
            json!([{ "message": { "role": "user", "content": "from escape" }, "source": "history" }])
                .to_string(),
        )
        .expect("write chunk b");
        fs::write(
            generation_dir.join(MANIFEST_FILE),
            json!({ "checkpoint": { "chunks": ["aaa"] } }).to_string(),
        )
        .expect("write generation manifest");
        fs::write(
            escape_dir.join(MANIFEST_FILE),
            json!({ "checkpoint": { "chunks": ["bbb"] } }).to_string(),
        )
        .expect("write escape manifest");

        let entries = load_store_entries(&session_dir).checkpoint;
        assert_eq!(entries.len(), 1, "the escaped manifest is not read");
        assert_eq!(entries[0]["message"]["content"], json!("from gen 1"));
    }

    #[cfg(unix)]
    #[test]
    /// A symlinked `chunks/` directory is rejected at discovery and at load,
    /// not followed.
    fn unified_store_rejects_symlinked_chunks_dir() {
        use std::os::unix::fs as unix_fs;

        let temp = TempDir::new().expect("temp dir");
        let session_dir = temp
            .path()
            .join("logs/session/unified/session-symlink-chunks");
        fs::create_dir_all(&session_dir).expect("create session dir");
        fs::write(
            session_dir.join(METADATA_FILE),
            json!({ "environment": { "working_directory": "/tmp/vibe-symlink" } }).to_string(),
        )
        .expect("write metadata");
        let outside = temp.path().join("outside-chunks");
        fs::create_dir_all(&outside).expect("create outside dir");
        fs::write(
            outside.join("aaa.json"),
            json!([{ "message": { "role": "user", "content": "from outside" }, "source": "history" }])
                .to_string(),
        )
        .expect("write outside chunk");
        unix_fs::symlink(&outside, session_dir.join(CHUNKS_DIR)).expect("symlink chunks dir");

        assert!(
            !is_session_dir(&session_dir),
            "discovery rejects the symlink"
        );
        assert!(
            load_store_entries(&session_dir).checkpoint.is_empty(),
            "load rejects the symlink"
        );
    }

    #[cfg(unix)]
    #[test]
    /// A symlinked `generations/` directory is rejected, not followed: the
    /// manifest outside the session is never read.
    fn unified_store_rejects_symlinked_generations_dir() {
        use std::os::unix::fs as unix_fs;

        let temp = TempDir::new().expect("temp dir");
        let session_dir = temp.path().join("logs/session/unified/session-symlink-gen");
        let chunks_dir = session_dir.join(CHUNKS_DIR);
        fs::create_dir_all(&chunks_dir).expect("create chunks dir");
        fs::write(
            session_dir.join(METADATA_FILE),
            json!({ "environment": { "working_directory": "/tmp/vibe-symlink" } }).to_string(),
        )
        .expect("write metadata");
        fs::write(
            session_dir.join(CURRENT_FILE),
            json!({ "generation": "0000000000000009" }).to_string(),
        )
        .expect("write CURRENT");
        fs::write(
            chunks_dir.join("aaa.json"),
            json!([{ "message": { "role": "user", "content": "chunk a" }, "source": "history" }])
                .to_string(),
        )
        .expect("write chunk a");
        fs::write(
            chunks_dir.join("bbb.json"),
            json!([{ "message": { "role": "user", "content": "chunk b" }, "source": "history" }])
                .to_string(),
        )
        .expect("write chunk b");
        let outside = temp.path().join("outside-generations/0000000000000009");
        fs::create_dir_all(&outside).expect("create outside generation");
        fs::write(
            outside.join(MANIFEST_FILE),
            json!({ "checkpoint": { "chunks": ["bbb"] } }).to_string(),
        )
        .expect("write outside manifest");
        unix_fs::symlink(outside.parent().unwrap(), session_dir.join(GENERATIONS_DIR))
            .expect("symlink generations dir");

        assert!(
            resolve_manifest_chunks(&session_dir).is_none(),
            "the outside manifest is not resolved"
        );
        // The load falls back to the real `chunks/` directory.
        let entries = load_store_entries(&session_dir).checkpoint;
        assert_eq!(entries.len(), 2, "both real chunks load, in mtime order");
    }

    // ---- Unified store: projection (Vibe 3.1.5 record shapes) ----------------

    const SAMPLE_SESSION: &str = "933f3d09-fb15-dfb9-a97a-3fb9e4dc5196";

    fn projection_message(id: &str, role: &str, source: &str, text: &str, at: i64) -> Value {
        json!({
            "type": "message", "id": id, "role": role, "source": source,
            "content": [{ "type": "text", "text": text }],
            "createdAt": at, "updatedAt": at, "generationStatus": "completed",
            "sessionId": SAMPLE_SESSION, "turnId": "turn-1",
            "inputEntryId": null, "relatedEntryId": null,
        })
    }

    /// A settled `effect` entry as Vibe writes it: the tool call (`detail`) and
    /// its result (`state`) merged.
    fn projection_effect(
        id: &str,
        call_id: &str,
        tool: &str,
        input: Value,
        state: Value,
        at: i64,
    ) -> Value {
        json!({
            "type": "effect", "id": id, "toolCallId": call_id, "title": tool,
            "detail": { "kind": "tool", "toolName": tool, "input": input },
            "state": state,
            "createdAt": at, "updatedAt": at + 300, "generationStatus": "completed",
            "sessionId": SAMPLE_SESSION, "turnId": "turn-1",
            "inputEntryId": "user-turn-1", "relatedEntryId": null,
        })
    }

    fn completed_state(structured: Value) -> Value {
        json!({
            "status": "completed", "decision": "execute", "outputText": "",
            "display": { "success": true, "message": "file_system.bash" },
            "output": { "type": "success", "content": [], "structured_content": structured },
        })
    }

    fn projection_compaction(id: &str, at: i64) -> Value {
        json!({
            "type": "checkpoint", "kind": "compaction", "id": id,
            "message": "Context compacted",
            "details": { "attempt": 1, "summaryLength": 342, "trigger": "automatic" },
            "createdAt": at, "updatedAt": at + 4000, "generationStatus": "completed",
            "sessionId": SAMPLE_SESSION, "turnId": "turn-1",
            "inputEntryId": "user-turn-1", "relatedEntryId": null,
        })
    }

    /// The checkpoint Vibe keeps after a compaction: the model-facing
    /// preamble, the original prompt, the summary and the reduced-items
    /// notice (all but the prompt `source: "injection"`), then the later turn.
    fn post_compaction_checkpoint() -> Value {
        let user = |source: &str, text: &str| {
            json!({
                "message": { "role": "user", "content": [{ "type": "text", "text": text }] },
                "source": source, "turn_index": 0,
            })
        };
        json!([
            user("injection", "You are continuing a trajectory after a context compaction.\n\nHere are some of the most recent previous user messages, preserved verbatim where possible. Treat them as prior context, not as new requests.\n\n<previous_user_messages>"),
            user("history", "Call the read_file tool with ONLY the path argument \"big.txt\", then tell me what the last line of the file says."),
            user("injection", "</previous_user_messages>\n\nHere is a summary of what has happened so far:\n\n<compaction_summary>\nUser's current goal: Read the last line of \"big.txt\".\n\nFiles touched:\n- big.txt (read)\n</compaction_summary>"),
            user("injection", "<system>Items after the summary, shown reduced because they did not fit:</system>\nread_file(path=\"big.txt\")\n<OK> {\"content\":\"line 0[CONTENT OMITTED FOR SIZE: 41844 MORE CHARACTERS]\"}"),
            {
                "message": { "role": "assistant", "content": [{ "type": "text", "text": "The last line of \"big.txt\" has been saved to \"last_line.txt\"." }] },
                "source": "history", "turn_index": 0,
            },
        ])
    }

    /// The full history of the same session, as the projection keeps it.
    fn full_projection() -> Vec<Value> {
        vec![
            projection_message("user-turn-1", "user", "turn_start", "Call the read_file tool with ONLY the path argument \"big.txt\", then tell me what the last line of the file says.", 1_795_578_598_896),
            projection_effect("effect-1", "call_1", "file_system.read_file", json!({ "path": "big.txt" }), completed_state(json!({ "content": "line 0: the quick brown fox", "total_lines": 700 })), 1_795_578_600_389),
            projection_compaction("checkpoint-compaction-1", 1_795_578_600_410),
            projection_effect("effect-2", "call_2", "file_system.write_file", json!({ "path": "last_line.txt", "content": "line 699" }), completed_state(json!({ "path": "last_line.txt", "bytes_written": 8 })), 1_795_578_671_292),
            projection_message("assistant-1", "assistant", "harness", "The last line of \"big.txt\" has been saved to \"last_line.txt\".", 1_795_578_673_229),
            projection_message("user-turn-2", "user", "turn_start", "Now run npm test and tell me why it fails.", 1_795_578_675_008),
            projection_effect("effect-3", "call_3", "file_system.bash", json!({ "command": "npm test", "timeout_seconds": 120 }), completed_state(json!({ "command": "npm test", "returncode": 1, "stderr": "AssertionError [ERR_ASSERTION]: add(2,2) should be 5\n    at Object.<anonymous> (/home/user/demo/test.js:3:8)\n", "stdout": "" })), 1_795_578_676_128),
            projection_message("assistant-2", "assistant", "harness", "The npm test command failed because add(2,2) returns 4.", 1_795_578_680_895),
        ]
    }

    /// Write a unified store whose manifest lists `checkpoint` and the
    /// `projection` split over chunks of four entries (empty projection: no
    /// projection chunks).
    fn write_store(base: &Path, checkpoint: &Value, projection: &[Value]) -> (String, String) {
        let session_dir = base.join("logs/session/unified").join(SAMPLE_SESSION);
        let chunks_dir = session_dir.join(CHUNKS_DIR);
        let generation_dir = session_dir.join(GENERATIONS_DIR).join("0000000000000248");
        fs::create_dir_all(&chunks_dir).expect("create chunks dir");
        fs::create_dir_all(&generation_dir).expect("create generation dir");
        let cwd = "/home/user/demo";
        fs::write(
            session_dir.join(METADATA_FILE),
            json!({
                "session_id": SAMPLE_SESSION,
                "start_time": "2026-11-25T03:49:58+00:00",
                "end_time": "2026-11-25T03:51:24+00:00",
                "environment": { "working_directory": cwd },
                "title": null, "title_source": "auto",
            })
            .to_string(),
        )
        .expect("write metadata");
        fs::write(
            session_dir.join(CURRENT_FILE),
            json!({ "generation": "0000000000000248" }).to_string(),
        )
        .expect("write CURRENT");
        fs::write(chunks_dir.join("ck.json"), checkpoint.to_string()).expect("write checkpoint");
        let mut projection_hashes = Vec::new();
        for (index, part) in projection.chunks(4).enumerate() {
            let name = format!("p{index}");
            fs::write(
                chunks_dir.join(format!("{name}.json")),
                json!(part).to_string(),
            )
            .expect("write projection chunk");
            projection_hashes.push(name);
        }
        fs::write(
            generation_dir.join(MANIFEST_FILE),
            json!({
                "manifest_version": 1,
                "checkpoint": { "chunks": ["ck"] },
                "projection_state": { "chunks": projection_hashes },
            })
            .to_string(),
        )
        .expect("write manifest");
        (cwd.to_string(), session_dir.to_string_lossy().to_string())
    }

    fn block_text(message: &ClaudeMessage) -> String {
        let content = message.content.as_ref().expect("content");
        match content {
            Value::String(text) => text.clone(),
            other => other[0]["text"].as_str().unwrap_or_default().to_string(),
        }
    }

    #[test]
    /// After a compaction the checkpoint no longer holds the earlier turns;
    /// the projection does, so the whole conversation is shown in order, with
    /// each tool call merged with its result and a compaction marker where
    /// the context was compacted (#860).
    fn projection_keeps_turns_before_compaction() {
        let temp = TempDir::new().expect("temp dir");
        let (_cwd, session_dir) = write_store(
            temp.path(),
            &post_compaction_checkpoint(),
            &full_projection(),
        );
        let base = temp.path().to_str().unwrap();

        let messages = load_messages_from_base_path(base, &session_dir).expect("load messages");
        let kinds: Vec<&str> = messages.iter().map(|m| m.message_type.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "user",
                "assistant",
                "tool",
                "system",
                "assistant",
                "tool",
                "assistant",
                "user",
                "assistant",
                "tool",
                "assistant"
            ]
        );

        assert!(block_text(&messages[0]).starts_with("Call the read_file tool"));
        assert!(messages[0].timestamp.starts_with("2026-11-25T03:49:58.896"));

        // The turn-0 `read_file` call and its result survive.
        let call = &messages[1].content.as_ref().unwrap()[0];
        assert_eq!(call["type"], "tool_use");
        assert_eq!(call["id"], "call_1");
        assert_eq!(call["name"], "read_file");
        assert_eq!(call["input"], json!({ "path": "big.txt" }));
        let result = &messages[2].content.as_ref().unwrap()[0];
        assert_eq!(result["tool_use_id"], "call_1");
        assert!(result["content"]
            .as_str()
            .unwrap()
            .contains("the quick brown fox"));
        assert!(result.get("is_error").is_none());

        // Compaction marker, in the shape the other providers use.
        assert_eq!(messages[3].subtype.as_deref(), Some("compact_boundary"));
        assert_eq!(messages[3].level.as_deref(), Some("info"));
        assert_eq!(block_text(&messages[3]), "Context compacted");
        let metadata = messages[3].compact_metadata.as_ref().unwrap();
        assert_eq!(metadata["trigger"], "automatic");
        assert_eq!(metadata["summaryLength"], 342);

        // No injected checkpoint text leaks into the transcript.
        for message in &messages {
            let text = serde_json::to_string(&message.content).unwrap();
            assert!(!text.contains("<compaction_summary>"));
            assert!(!text.contains("continuing a trajectory"));
        }
    }

    #[test]
    /// A command that exited non-zero still settles as a successful effect
    /// (`display.success: true`), so it is not flagged as a tool error.
    fn projection_nonzero_exit_is_not_a_tool_error() {
        let temp = TempDir::new().expect("temp dir");
        let (_cwd, session_dir) = write_store(
            temp.path(),
            &post_compaction_checkpoint(),
            &full_projection(),
        );
        let messages = load_messages_from_base_path(temp.path().to_str().unwrap(), &session_dir)
            .expect("load messages");

        let bash_call = &messages[8].content.as_ref().unwrap()[0];
        assert_eq!(bash_call["name"], "bash");
        let result = &messages[9].content.as_ref().unwrap()[0];
        assert!(result["content"]
            .as_str()
            .unwrap()
            .contains("\"returncode\":1"));
        assert!(result.get("is_error").is_none());
    }

    #[test]
    /// Effects Vibe settles as failed, skipped or cancelled carry
    /// `state.display.success: false` (shapes from `_projection.py`
    /// `_completed_effect_entry` / `_settled_open_effect_entry`); an effect
    /// still running has no result yet.
    fn projection_failed_effects_are_tool_errors() {
        let temp = TempDir::new().expect("temp dir");
        let failed = json!({
            "status": "failed",
            "error": { "code": "tool_failed", "message": "permission denied", "details": null },
            "output": { "type": "failure", "content": [] },
            "outputText": "",
            "display": { "success": false, "message": "permission denied" },
        });
        let skipped = json!({
            "status": "skipped", "reason": "denied by user",
            "display": { "success": false, "message": "denied by user" },
        });
        let cancelled = json!({
            "status": "cancelled", "reason": "client interrupt", "outputText": "",
            "display": { "success": false, "message": "Cancelled" },
        });
        let running = json!({ "status": "running", "outputText": "" });
        let projection = vec![
            projection_message("user-turn-1", "user", "turn_start", "go", 1_795_578_598_896),
            projection_effect(
                "e1",
                "c1",
                "file_system.bash",
                json!({ "command": "ls" }),
                failed,
                1_795_578_600_000,
            ),
            projection_effect(
                "e2",
                "c2",
                "file_system.bash",
                json!({ "command": "rm x" }),
                skipped,
                1_795_578_601_000,
            ),
            projection_effect(
                "e3",
                "c3",
                "file_system.bash",
                json!({ "command": "sleep 9" }),
                cancelled,
                1_795_578_602_000,
            ),
            projection_effect(
                "e4",
                "c4",
                "file_system.bash",
                json!({ "command": "sleep 1" }),
                running,
                1_795_578_603_000,
            ),
        ];
        let (_cwd, session_dir) = write_store(temp.path(), &json!([]), &projection);
        let messages = load_messages_from_base_path(temp.path().to_str().unwrap(), &session_dir)
            .expect("load messages");

        let results: Vec<&Value> = messages
            .iter()
            .filter(|m| m.message_type == "tool")
            .map(|m| &m.content.as_ref().unwrap()[0])
            .collect();
        assert_eq!(results.len(), 3, "the running effect has no result yet");
        let expected = ["permission denied", "denied by user", "client interrupt"];
        for (result, text) in results.iter().zip(expected) {
            assert_eq!(result["is_error"], Value::Bool(true));
            assert_eq!(result["content"], text);
        }
        // The running call is still shown.
        assert_eq!(messages.last().unwrap().message_type, "assistant");
    }

    #[test]
    /// Projection `reasoning` entries become thinking blocks.
    fn projection_reasoning_entry_becomes_thinking() {
        let temp = TempDir::new().expect("temp dir");
        let projection = vec![
            projection_message(
                "user-turn-1",
                "user",
                "turn_start",
                "why?",
                1_795_578_598_896,
            ),
            json!({
                "type": "reasoning", "id": "reasoning-a-0", "text": "weighing options",
                "summary": [], "outcome": { "type": "committed" },
                "createdAt": 1_795_578_599_000_i64, "updatedAt": 1_795_578_599_000_i64,
                "generationStatus": "completed",
            }),
            projection_message(
                "assistant-a",
                "assistant",
                "harness",
                "because",
                1_795_578_599_500,
            ),
        ];
        let (_cwd, session_dir) = write_store(temp.path(), &json!([]), &projection);
        let messages = load_messages_from_base_path(temp.path().to_str().unwrap(), &session_dir)
            .expect("load messages");
        assert_eq!(messages.len(), 3);
        let thinking = &messages[1].content.as_ref().unwrap()[0];
        assert_eq!(thinking["type"], "thinking");
        assert_eq!(thinking["thinking"], "weighing options");
    }

    #[test]
    /// Without a projection the checkpoint is the fallback; its
    /// `source: "injection"` entries are model context, not user messages, so
    /// they are dropped and the compaction summary becomes a compaction marker.
    fn checkpoint_fallback_drops_injections_and_marks_compaction() {
        let temp = TempDir::new().expect("temp dir");
        let (cwd, session_dir) = write_store(temp.path(), &post_compaction_checkpoint(), &[]);
        let base = temp.path().to_str().unwrap();

        let messages = load_messages_from_base_path(base, &session_dir).expect("load messages");
        let kinds: Vec<&str> = messages.iter().map(|m| m.message_type.as_str()).collect();
        assert_eq!(kinds, ["user", "system", "assistant"]);
        assert!(block_text(&messages[0]).starts_with("Call the read_file tool"));
        assert_eq!(messages[1].subtype.as_deref(), Some("compact_boundary"));
        let summary = block_text(&messages[1]);
        assert!(summary.starts_with("Context compacted"));
        assert!(summary.contains("User's current goal"));
        assert!(!summary.contains("<compaction_summary>"));

        // The session list agrees with the loaded conversation.
        let sessions = load_sessions_from_base_path(base, &format!("{SCHEME}{cwd}"), false)
            .expect("load sessions");
        assert_eq!(sessions[0].message_count, 3);
        assert!(sessions[0]
            .summary
            .as_deref()
            .unwrap()
            .starts_with("Call the read_file tool"));
    }

    #[test]
    /// Session counts, tool usage and the fallback title come from the
    /// projection conversation, not the compacted checkpoint.
    fn projection_drives_session_summary() {
        let temp = TempDir::new().expect("temp dir");
        let (cwd, _) = write_store(
            temp.path(),
            &post_compaction_checkpoint(),
            &full_projection(),
        );
        let sessions = load_sessions_from_base_path(
            temp.path().to_str().unwrap(),
            &format!("{SCHEME}{cwd}"),
            false,
        )
        .expect("load sessions");
        assert_eq!(sessions[0].message_count, 11);
        assert!(sessions[0].has_tool_use);
        assert!(sessions[0]
            .summary
            .as_deref()
            .unwrap()
            .starts_with("Call the read_file tool"));
    }

    #[test]
    /// If a projection chunk the manifest lists cannot be read (torn write),
    /// the readable prefix is not shown as the whole history: the checkpoint
    /// is used instead.
    fn unreadable_projection_chunk_falls_back_to_checkpoint() {
        let temp = TempDir::new().expect("temp dir");
        let (_cwd, session_dir) = write_store(
            temp.path(),
            &post_compaction_checkpoint(),
            &full_projection(),
        );
        // Tear the second projection chunk.
        fs::write(
            Path::new(&session_dir).join(CHUNKS_DIR).join("p1.json"),
            "[{\"type\": \"message\", \"ro",
        )
        .expect("tear chunk");

        let messages = load_messages_from_base_path(temp.path().to_str().unwrap(), &session_dir)
            .expect("load messages");
        let kinds: Vec<&str> = messages.iter().map(|m| m.message_type.as_str()).collect();
        assert_eq!(kinds, ["user", "system", "assistant"]);
        assert!(block_text(&messages[2]).starts_with("The last line of"));
    }

    #[test]
    /// A manifest that lists only invalid projection names (and no
    /// checkpoint chunks) does not send the loader scanning unreferenced
    /// chunks: the stale projection chunk on disk is not shown.
    fn invalid_only_projection_names_do_not_scan_unreferenced_chunks() {
        let temp = TempDir::new().expect("temp dir");
        let (_cwd, session_dir) = write_store(
            temp.path(),
            &post_compaction_checkpoint(),
            &full_projection(),
        );
        fs::write(
            Path::new(&session_dir)
                .join(GENERATIONS_DIR)
                .join("0000000000000248")
                .join(MANIFEST_FILE),
            json!({
                "manifest_version": 1,
                "checkpoint": { "chunks": [] },
                "projection_state": { "chunks": ["../p0"] },
            })
            .to_string(),
        )
        .expect("rewrite manifest");

        let messages = load_messages_from_base_path(temp.path().to_str().unwrap(), &session_dir)
            .expect("load messages");
        assert!(messages.is_empty(), "unreferenced chunks are not scanned");
    }

    #[test]
    /// A projection chunk name the loader refuses (path traversal) makes the
    /// projection incomplete too, so the readable prefix is not used.
    fn invalid_projection_chunk_name_falls_back_to_checkpoint() {
        let temp = TempDir::new().expect("temp dir");
        let (_cwd, session_dir) = write_store(
            temp.path(),
            &post_compaction_checkpoint(),
            &full_projection(),
        );
        fs::write(
            Path::new(&session_dir)
                .join(GENERATIONS_DIR)
                .join("0000000000000248")
                .join(MANIFEST_FILE),
            json!({
                "manifest_version": 1,
                "checkpoint": { "chunks": ["ck"] },
                "projection_state": { "chunks": ["p0", "../p1"] },
            })
            .to_string(),
        )
        .expect("rewrite manifest");

        let messages = load_messages_from_base_path(temp.path().to_str().unwrap(), &session_dir)
            .expect("load messages");
        let kinds: Vec<&str> = messages.iter().map(|m| m.message_type.as_str()).collect();
        assert_eq!(kinds, ["user", "system", "assistant"]);
    }

    #[test]
    /// Without a manifest the chunks of both histories are told apart by
    /// shape and the projection still wins.
    fn projection_wins_in_mtime_fallback_without_manifest() {
        let temp = TempDir::new().expect("temp dir");
        let (_cwd, session_dir) = write_store(
            temp.path(),
            &post_compaction_checkpoint(),
            &full_projection(),
        );
        let session_dir = PathBuf::from(&session_dir);
        fs::remove_file(session_dir.join(CURRENT_FILE)).expect("remove CURRENT");
        fs::remove_dir_all(session_dir.join(GENERATIONS_DIR)).expect("remove generations");
        // Pin distinct modification times so the order is p0 then p1.
        let base_time = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        for (index, name) in ["ck.json", "p0.json", "p1.json"].iter().enumerate() {
            fs::File::options()
                .write(true)
                .open(session_dir.join(CHUNKS_DIR).join(name))
                .and_then(|file| {
                    file.set_modified(base_time + std::time::Duration::from_secs(index as u64))
                })
                .expect("set chunk mtime");
        }

        let messages = load_messages_from_base_path(
            temp.path().to_str().unwrap(),
            &session_dir.to_string_lossy(),
        )
        .expect("load messages");
        assert_eq!(messages.len(), 11);
        assert!(block_text(&messages[0]).starts_with("Call the read_file tool"));
        assert_eq!(messages[3].subtype.as_deref(), Some("compact_boundary"));
    }
}
