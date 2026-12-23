//! Session loading functions

use super::timestamp_fill::fill_missing_timestamps;
use crate::commands::stats::session_files::{self, FileVersion};
use crate::models::{ClaudeMessage, ClaudeSession, MessagePage, RawLogEntry};
use crate::utils::{extract_project_name, find_line_starts};
use chrono::{DateTime, Utc};
use memmap2::Mmap;
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Cache entry for a single session file (supports incremental parsing)
#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct CachedSessionMetadata {
    version: FileVersion,
    /// The key used to select this candidate, retained when a page warms the
    /// cache so a numeric offset cannot skip another file on the next page.
    page_sort_key: i64,
    record_guard: Option<String>,
    /// Cached session data (None if file had no valid messages)
    session: Option<ClaudeSession>,
    /// Number of sidechain messages (for filtering adjustment)
    sidechain_count: usize,
    /// Whether `tool_use` was detected (for incremental updates)
    has_tool_use: bool,
    /// Whether errors were detected (for incremental updates)
    has_errors: bool,
    /// First user content (for multi-tier fallback)
    #[serde(default)]
    first_user_content: Option<String>,
    /// Last user content (for multi-tier fallback)
    #[serde(default)]
    last_user_content: Option<String>,
    /// First assistant text (for multi-tier fallback)
    #[serde(default)]
    first_assistant_text: Option<String>,
    /// Rename name from /rename command
    #[serde(default)]
    rename_name: Option<String>,
}

/// Session metadata cache file structure
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct SessionMetadataCache {
    /// Version for cache invalidation on format changes
    version: u32,
    /// Map of file path -> cached metadata
    entries: HashMap<String, CachedSessionMetadata>,
}

// Bumped 8 -> 9: ClaudeSession gained the `entrypoint` field, so stale caches
// must be invalidated to force a reparse that populates it.
// Bumped 9 -> 10: rename_name is now also extracted from `/branch` custom-title
// events (not just `/rename`), AND Claude project names are derived from the
// JSONL `cwd` when available; stale caches must be invalidated to pick both up.
// Bumped 10 -> 11: a verifiable folder name now takes priority over the JSONL
// `cwd` for the project name (handles sessions moved between project folders);
// stale caches must be invalidated to recompute project_name.
// Bumped 11 -> 12: Claude Code `ai-title` records now set the session title
// (and are no longer counted as messages); stale caches must be invalidated.
// Bumped 12 -> 13: Claude Code `api-request*` records are no longer counted as
// messages, so a cached count could keep a subagent transcript listed (#735).
// Bumped 13 -> 14: full file versions and stable page membership.
const CACHE_VERSION: u32 = 14;
const DEFAULT_SESSION_PAGE_LIMIT: usize = 250;
const MAX_SESSION_PAGE_LIMIT: usize = 500;

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPage<T = ClaudeSession> {
    pub sessions: Vec<T>,
    pub total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_count: Option<usize>,
    pub offset: usize,
    pub limit: usize,
    pub next_offset: usize,
    pub has_more: bool,
}

/// Get the cache file path for a project
fn get_cache_path(project_path: &str) -> PathBuf {
    PathBuf::from(project_path).join(".session_cache.json")
}

/// Load cache from disk. The cache file lies in the project's history
/// folder, so it is opened as a history file is: a symlink or a FIFO named
/// like it is no cache (`session_files::open_history_file`).
fn load_cache(project_path: &str) -> SessionMetadataCache {
    let cache_path = get_cache_path(project_path);
    let mut content = String::new();
    let read = session_files::open_history_file(&cache_path)
        .and_then(|mut file| std::io::Read::read_to_string(&mut file, &mut content));
    if read.is_ok() {
        if let Ok(cache) = serde_json::from_str::<SessionMetadataCache>(&content) {
            if cache.version == CACHE_VERSION {
                return cache;
            }
        }
    }
    SessionMetadataCache::default()
}

/// Save cache to disk atomically (best effort, errors are ignored)
fn save_cache(project_path: &str, cache: &SessionMetadataCache) {
    let cache_path = get_cache_path(project_path);
    // An exclusive temporary file avoids collisions between simultaneous
    // scans. Persist replaces the destination atomically, including Windows.
    let Ok(mut temp) = tempfile::NamedTempFile::new_in(project_path) else {
        return;
    };
    {
        use std::io::Write;
        let mut writer = std::io::BufWriter::new(temp.as_file_mut());
        if serde_json::to_writer(&mut writer, cache).is_err() || writer.flush().is_err() {
            return;
        }
    }
    let _ = temp.persist(cache_path);
}

impl CachedSessionMetadata {
    fn from_result(
        version: FileVersion,
        page_sort_key: i64,
        result: Option<&SessionExtractionResult>,
    ) -> Self {
        Self {
            version,
            page_sort_key,
            record_guard: result.and_then(|r| r.record_guard.clone()),
            session: result.map(|r| r.session.clone()),
            sidechain_count: result.map_or(0, |r| r.sidechain_count),
            has_tool_use: result.is_some_and(|r| r.has_tool_use),
            has_errors: result.is_some_and(|r| r.has_errors),
            first_user_content: result.and_then(|r| r.first_user_content.clone()),
            last_user_content: result.and_then(|r| r.last_user_content.clone()),
            first_assistant_text: result.and_then(|r| r.first_assistant_text.clone()),
            rename_name: result.and_then(|r| r.rename_name.clone()),
        }
    }

    fn resume(&self, current: FileVersion) -> Option<IncrementalParseState> {
        let session = self.session.as_ref()?;
        if self.version.id != current.id || self.version.len >= current.len || self.version.len == 0
        {
            return None;
        }
        Some(IncrementalParseState {
            previous: self.version,
            record_guard: self.record_guard.clone()?,
            message_count: session.message_count,
            sidechain_count: self.sidechain_count,
            last_timestamp: Some(session.last_message_time.clone()),
            has_tool_use: self.has_tool_use,
            has_errors: self.has_errors,
            session_id: Some(session.actual_session_id.clone()),
            first_timestamp: Some(session.first_message_time.clone()),
            summary: session.summary.clone(),
            first_user_content: self.first_user_content.clone(),
            last_user_content: self.last_user_content.clone(),
            first_assistant_text: self.first_assistant_text.clone(),
            rename_name: self.rename_name.clone(),
            entrypoint: session.entrypoint.clone(),
            project_name: Some(session.project_name.clone()),
        })
    }
}

/// Data needed for incremental parsing continuation
#[derive(Clone)]
struct IncrementalParseState {
    previous: FileVersion,
    record_guard: String,
    /// Previous message count
    message_count: usize,
    /// Previous sidechain count
    sidechain_count: usize,
    /// Previous last timestamp
    last_timestamp: Option<String>,
    /// Already detected `tool_use`
    has_tool_use: bool,
    /// Already detected errors
    has_errors: bool,
    /// Session ID (already known)
    session_id: Option<String>,
    /// First timestamp (already known)
    first_timestamp: Option<String>,
    /// Summary (already known)
    summary: Option<String>,
    /// First user content (already known)
    first_user_content: Option<String>,
    /// Last user content (already known, for fallback)
    last_user_content: Option<String>,
    /// First assistant text (already known, for fallback)
    first_assistant_text: Option<String>,
    /// Rename name from /rename command (already known)
    rename_name: Option<String>,
    /// Originating client entrypoint (already known)
    entrypoint: Option<String>,
    /// Project display name (already known)
    project_name: Option<String>,
}

/// Minimal struct for fast line classification (avoids full parsing)
#[derive(serde::Deserialize)]
struct LineClassifier {
    #[serde(rename = "type")]
    message_type: String,
    subtype: Option<String>,
    #[serde(rename = "isSidechain")]
    is_sidechain: Option<bool>,
    #[serde(rename = "isMeta")]
    is_meta: Option<bool>,
    // Presence only (no allocation): the parser drops a line with neither.
    #[serde(rename = "sessionId")]
    session_id: Option<serde::de::IgnoredAny>,
    timestamp: Option<serde::de::IgnoredAny>,
}

/// Minimal struct for extracting session metadata without full message parsing
#[derive(serde::Deserialize)]
struct SessionMetadataEntry {
    #[serde(rename = "type")]
    message_type: String,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    timestamp: Option<String>,
    #[serde(rename = "isSidechain")]
    is_sidechain: Option<bool>,
    #[serde(rename = "isMeta")]
    is_meta: Option<bool>,
    summary: Option<String>,
    subtype: Option<String>,
    content: Option<serde_json::Value>,
    #[serde(rename = "toolUse")]
    tool_use: Option<serde_json::Value>,
    #[serde(rename = "toolUseResult")]
    tool_use_result: Option<serde_json::Value>,
    entrypoint: Option<String>,
    cwd: Option<String>,
    message: Option<SessionMetadataMessage>,
    #[serde(rename = "customTitle")]
    custom_title: Option<String>,
    #[serde(rename = "aiTitle")]
    ai_title: Option<String>,
}

#[derive(serde::Deserialize)]
struct SessionMetadataMessage {
    content: Option<serde_json::Value>,
}

/// Minimal classifier for fast line counting (smaller than `SessionMetadataEntry`)
#[derive(serde::Deserialize)]
struct QuickLineClassifier {
    #[serde(rename = "type")]
    message_type: String,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    timestamp: Option<String>,
    #[serde(rename = "isSidechain")]
    is_sidechain: Option<bool>,
    #[serde(rename = "isMeta")]
    is_meta: Option<bool>,
    entrypoint: Option<String>,
    #[serde(rename = "customTitle")]
    custom_title: Option<String>,
    #[serde(rename = "aiTitle")]
    ai_title: Option<String>,
}

/// Fast session metadata extraction result
struct SessionExtractionResult {
    session: ClaudeSession,
    sidechain_count: usize,
    version: Option<FileVersion>,
    record_guard: Option<String>,
    /// Whether `tool_use` was detected
    has_tool_use: bool,
    /// Whether errors were detected
    has_errors: bool,
    /// First user content (for incremental caching)
    first_user_content: Option<String>,
    /// Last user content (for incremental caching)
    last_user_content: Option<String>,
    /// First assistant text (for incremental caching)
    first_assistant_text: Option<String>,
    /// Rename name from /rename command (for caching)
    rename_name: Option<String>,
}

/// The lines of a session file for a metadata scan. A line that is not UTF-8
/// is skipped; any other read error ends the scan. `BufRead::lines` returns
/// such an error again on every call (each read of a directory fails), so a
/// scan that skipped it as well never ended.
fn session_lines(reader: impl BufRead) -> impl Iterator<Item = String> {
    reader
        .lines()
        .map_while(|line| match line {
            Ok(line) => Some(Some(line)),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => Some(None),
            Err(_) => None,
        })
        .flatten()
}

/// An inexpensive guard against replacing the beginning or rewriting the
/// final record in place before appending. This is a sample, not a digest of
/// the entire file. Keep the metadata fast path bounded even for long logs.
fn record_guard(file: &mut fs::File, len: u64) -> Option<String> {
    const SAMPLE: u64 = 4096;
    let mut hash = Sha256::new();
    let mut buf = [0; SAMPLE as usize];
    let mut end = 0;
    for offset in [0, len.saturating_sub(SAMPLE).max(SAMPLE)] {
        if offset >= len {
            break;
        }
        file.seek(SeekFrom::Start(offset)).ok()?;
        let size = usize::try_from((len - offset).min(SAMPLE)).ok()?;
        file.read_exact(&mut buf[..size]).ok()?;
        hash.update(&buf[..size]);
        end = buf[size - 1];
    }
    (end == b'\n').then(|| format!("{:x}", hash.finalize()))
}

/// Extract all or just the newly appended records. Only a successful scan
/// with no displayable messages is an empty session. Failed reads must be
/// retried even if permissions change without changing the file version.
fn extract_session_metadata(
    file_path: &Path,
    root: &Path,
    incremental_state: Option<IncrementalParseState>,
) -> Result<Option<SessionExtractionResult>, String> {
    let (mut file, metadata) = session_files::open_session_file(file_path, root)?;
    let version = FileVersion::opened(&file, &metadata);
    // Only resume after a complete record. An unfinished JSON line may have
    // been skipped, while a valid final line without LF was already counted.
    // Reparse either case in full when more bytes arrive.
    let incremental_state = incremental_state.filter(|state| {
        version.is_some_and(|v| v.id == state.previous.id && v.len > state.previous.len)
            && record_guard(&mut file, state.previous.len).as_ref() == Some(&state.record_guard)
    });
    let record_guard = record_guard(&mut file, metadata.len());
    let last_modified = metadata
        .modified()
        .ok()
        .map(|t| {
            let dt: DateTime<Utc> = t.into();
            dt.to_rfc3339()
        })
        .unwrap_or_else(|| Utc::now().to_rfc3339());

    let file_path_str = file_path.to_string_lossy().to_string();

    // Initialize from incremental state or start fresh
    let (
        start_offset,
        mut message_count,
        mut sidechain_count,
        mut first_timestamp,
        mut last_timestamp,
        mut actual_session_id,
        mut session_summary,
        mut has_tool_use,
        mut has_errors,
        mut first_user_content,
        mut last_user_content,
        mut first_assistant_text,
        mut rename_name,
        mut entrypoint,
        mut session_cwd,
        incremental_project_name,
    ) = if let Some(ref state) = incremental_state {
        (
            state.previous.len,
            state.message_count,
            state.sidechain_count,
            state.first_timestamp.clone(),
            state.last_timestamp.clone(),
            state.session_id.clone(),
            state.summary.clone(),
            state.has_tool_use,
            state.has_errors,
            state.first_user_content.clone(),
            state.last_user_content.clone(),
            state.first_assistant_text.clone(),
            state.rename_name.clone(),
            state.entrypoint.clone(),
            None,
            state.project_name.clone(),
        )
    } else {
        (
            0u64, 0usize, 0usize, None, None, None, None, false, false, None, None, None, None,
            None, None, None,
        )
    };
    // Claude Code's auto-generated title (last `ai-title` record wins). Not
    // cached separately: on incremental parses a previously found ai-title is
    // already carried in `session_summary` (seeded from the final title).
    let mut ai_title: Option<String> = None;

    // Seek to start position for incremental parsing
    file.seek(SeekFrom::Start(start_offset))
        .map_err(|error| error.to_string())?;

    // Use larger buffer for better I/O performance on large files
    let mut reader = BufReader::with_capacity(
        64 * 1024,
        file.take(metadata.len().saturating_sub(start_offset)),
    );

    // For incremental parsing, we skip the metadata collection phase
    // since we already have it from the previous parse
    let is_incremental = incremental_state.is_some();
    let mut metadata_complete = is_incremental;
    let mut lines_processed = 0usize;
    const METADATA_PHASE_LINES: usize = 100; // Full parse first N lines

    for line in session_lines(&mut reader) {
        if line.trim().is_empty() {
            continue;
        }

        lines_processed += 1;

        // Phase 1: Full metadata extraction for first N lines (skip if incremental)
        if !metadata_complete && lines_processed <= METADATA_PHASE_LINES {
            if let Ok(entry) = serde_json::from_str::<SessionMetadataEntry>(&line) {
                if session_cwd.is_none() {
                    if let Some(ref cwd) = entry.cwd {
                        let trimmed = cwd.trim();
                        if !trimmed.is_empty() {
                            session_cwd = Some(trimmed.to_string());
                        }
                    }
                }

                // Handle summary messages
                if entry.message_type == "summary" {
                    if session_summary.is_none() {
                        session_summary = entry.summary;
                    }
                    continue;
                }

                if entry.message_type == "ai-title" {
                    if let Some(title) = try_extract_ai_title(entry.ai_title.as_deref()) {
                        ai_title = Some(title);
                    }
                    continue;
                }

                // Extract rename name from system/local_command messages before skipping
                if entry.message_type == "system" {
                    if let Some(name) = try_extract_rename(&entry) {
                        rename_name = Some(name);
                    }
                    continue;
                }

                // Extract rename name from /branch custom-title events before skipping
                if entry.message_type == "custom-title" {
                    if let Some(name) =
                        try_extract_custom_title(&entry.message_type, entry.custom_title.as_deref())
                    {
                        rename_name = Some(name);
                    }
                    continue;
                }

                // Skip other system message types
                if is_system_message_type(&entry.message_type) {
                    continue;
                }

                // Need timestamp or session_id to be valid
                if entry.session_id.is_none() && entry.timestamp.is_none() {
                    continue;
                }

                // Skip meta messages (internal/command-related messages)
                if entry.is_meta.unwrap_or(false) {
                    continue;
                }

                // Track sidechain messages separately
                let is_sidechain = entry.is_sidechain.unwrap_or(false);
                if is_sidechain {
                    sidechain_count += 1;
                }
                message_count += 1;

                // Track timestamps
                if let Some(ref ts) = entry.timestamp {
                    if first_timestamp.is_none() {
                        first_timestamp = Some(ts.clone());
                    }
                    last_timestamp = Some(ts.clone());
                }

                // Track session ID
                if actual_session_id.is_none() {
                    if let Some(ref sid) = entry.session_id {
                        actual_session_id = Some(sid.clone());
                    }
                }

                // Track originating client entrypoint (first hit wins)
                if entrypoint.is_none() {
                    if let Some(ref ep) = entry.entrypoint {
                        entrypoint = Some(ep.clone());
                    }
                }

                // Check for tool use
                if !has_tool_use {
                    if entry.tool_use.is_some() || entry.tool_use_result.is_some() {
                        has_tool_use = true;
                    } else if entry.message_type == "assistant" {
                        if let Some(ref msg) = entry.message {
                            if let Some(ref content) = msg.content {
                                if let Some(arr) = content.as_array() {
                                    for item in arr {
                                        if item.get("type").and_then(|v| v.as_str())
                                            == Some("tool_use")
                                        {
                                            has_tool_use = true;
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // Check for errors
                if !has_errors {
                    if let Some(ref result) = entry.tool_use_result {
                        if let Some(stderr) = result.get("stderr") {
                            if !stderr.as_str().unwrap_or("").is_empty() {
                                has_errors = true;
                            }
                        }
                    }
                }

                // Extract first user message for summary fallback
                // Note: last_user_content is tracked only within METADATA_PHASE_LINES (first 100 lines).
                // For longer sessions, the actual last user message may be beyond this limit.
                if entry.message_type == "user" {
                    if let Some(ref msg) = entry.message {
                        if let Some(ref content) = msg.content {
                            let user_text = extract_user_text(content);
                            if first_user_content.is_none() {
                                // Only store genuine user text (skip command displays like "/init")
                                let is_command = matches!(content, serde_json::Value::String(text) if !is_genuine_user_text(text));
                                if !is_command {
                                    first_user_content.clone_from(&user_text);
                                }
                            }
                            if let Some(text) = user_text {
                                last_user_content = Some(text);
                            }
                        }
                    }
                }

                // Extract first assistant text for fallback (resume summaries, etc.)
                if first_assistant_text.is_none() && entry.message_type == "assistant" {
                    if let Some(ref msg) = entry.message {
                        if let Some(ref content) = msg.content {
                            first_assistant_text = extract_assistant_text(content);
                        }
                    }
                }

                // Check if we have all essential metadata
                if actual_session_id.is_some()
                    && first_timestamp.is_some()
                    && (first_user_content.is_some() || session_summary.is_some())
                {
                    metadata_complete = true;
                }
            }
            continue;
        }

        // Phase 2: Fast counting with minimal parsing
        if let Ok(classifier) = serde_json::from_str::<QuickLineClassifier>(&line) {
            // Skip summary
            if classifier.message_type == "summary" {
                // Still capture summary if we don't have one
                if session_summary.is_none() {
                    if let Ok(entry) = serde_json::from_str::<SessionMetadataEntry>(&line) {
                        session_summary = entry.summary;
                    }
                }
                continue;
            }

            if classifier.message_type == "ai-title" {
                if let Some(title) = try_extract_ai_title(classifier.ai_title.as_deref()) {
                    ai_title = Some(title);
                }
                continue;
            }

            // Extract rename from system messages (using fast string check before full parse)
            if classifier.message_type == "system" {
                if line.contains("Session renamed to: ") {
                    if let Ok(entry) = serde_json::from_str::<SessionMetadataEntry>(&line) {
                        if let Some(name) = try_extract_rename(&entry) {
                            rename_name = Some(name);
                        }
                    }
                }
                continue;
            }

            // Extract rename from /branch custom-title events (already parsed above)
            if classifier.message_type == "custom-title" {
                if let Some(name) = try_extract_custom_title(
                    &classifier.message_type,
                    classifier.custom_title.as_deref(),
                ) {
                    rename_name = Some(name);
                }
                continue;
            }

            // Skip other system message types
            if is_system_message_type(&classifier.message_type) {
                continue;
            }

            // Need timestamp or session_id to be valid
            if classifier.session_id.is_none() && classifier.timestamp.is_none() {
                continue;
            }

            // Skip meta messages (internal/command-related messages)
            if classifier.is_meta.unwrap_or(false) {
                continue;
            }

            // Track sidechain messages separately
            let is_sidechain = classifier.is_sidechain.unwrap_or(false);
            if is_sidechain {
                sidechain_count += 1;
            }
            message_count += 1;

            // Update last timestamp
            if let Some(ts) = classifier.timestamp {
                last_timestamp = Some(ts);
            }

            // Track originating client entrypoint (first hit wins)
            if entrypoint.is_none() {
                if let Some(ep) = classifier.entrypoint {
                    entrypoint = Some(ep);
                }
            }

            // Quick tool_use check via string search (faster than full parse)
            if !has_tool_use
                && (line.contains("\"toolUse\"")
                    || line.contains("\"toolUseResult\"")
                    || line.contains("\"tool_use\""))
            {
                has_tool_use = true;
            }

            // Quick error check via string search
            if !has_errors && line.contains("\"stderr\"") && !line.contains("\"stderr\":\"\"") {
                has_errors = true;
            }
        }
    }

    if reader.get_ref().limit() != 0 {
        return Err("The session changed or could not be read completely".to_string());
    }
    if message_count == 0 {
        return Ok(None);
    }

    let raw_project_name = file_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("Unknown")
        .to_string();

    // A verifiable folder name is authoritative (handles sessions moved between
    // project folders, whose embedded `cwd` is stale); otherwise fall back to
    // the JSONL `cwd`, then the cached value, then a lossy folder-name decode.
    let verified_project_name = file_path
        .parent()
        .and_then(|p| p.to_str())
        .and_then(crate::utils::decode_project_path_verified)
        .as_deref()
        .and_then(project_display_name_from_path);
    let project_name = verified_project_name
        .or_else(|| {
            session_cwd
                .as_deref()
                .and_then(project_display_name_from_path)
        })
        .or(incremental_project_name)
        .unwrap_or_else(|| extract_project_name(&raw_project_name));
    // Rename name takes highest priority, then Claude Code's ai-title, then the
    // existing summary fallback chain
    let final_summary = rename_name
        .clone()
        .or(ai_title)
        .or(session_summary)
        .or(first_user_content.clone())
        .or(first_assistant_text.clone())
        .or(last_user_content.clone());

    Ok(Some(SessionExtractionResult {
        session: ClaudeSession {
            session_id: file_path_str.clone(),
            actual_session_id: actual_session_id.unwrap_or_else(|| "unknown-session".to_string()),
            file_path: file_path_str,
            project_name,
            message_count,
            first_message_time: first_timestamp.unwrap_or_else(|| Utc::now().to_rfc3339()),
            last_message_time: last_timestamp
                .clone()
                .unwrap_or_else(|| Utc::now().to_rfc3339()),
            last_modified,
            has_tool_use,
            has_errors,
            summary: final_summary,
            is_renamed: rename_name.is_some(),
            provider: None,
            storage_type: None,
            entrypoint,
        },
        sidechain_count,
        version,
        record_guard,
        has_tool_use,
        has_errors,
        first_user_content,
        last_user_content,
        first_assistant_text,
        rename_name,
    }))
}

/// Message types that should always be excluded from the viewer
const EXCLUDED_MESSAGE_TYPES: [&str; 10] = [
    "progress",
    "queue-operation",
    "file-history-snapshot",
    "last-prompt",
    "pr-link",
    // Emitted alongside "custom-title" by the `/branch` command; redundant with it
    // (same name), so it's excluded from the viewer rather than used as a rename source.
    "agent-name",
    // Claude Code's auto-generated session title; used as the session name, not a message.
    "ai-title",
    // Claude Code's record of each API request it sent (2.1.302 and later): the
    // request, its content-addressed message blobs, and its prompt shape. A blob's
    // `message` repeats a conversation message, and none of these records carries
    // `isSidechain`, so counting them listed every subagent transcript as a
    // session of its own (#735). Real-record counts, keys only: the 60 newest
    // local transcripts on 2026-11-07 (Claude Code 2.1.317 to 2.1.319) held
    // 1,541 `api-request`, 1,749 `api-request-blob` and 89 `api-request-shape`
    // records, and no record of the three types had an `isSidechain` key.
    "api-request",
    "api-request-blob",
    "api-request-shape",
];

/// System subtypes that are internal metadata (excluded from the viewer).
/// Subtypes NOT in this list (`local_command`, `compact_boundary`, `api_error`, etc.)
/// are shown to the user via `SystemMessageRenderer`.
const HIDDEN_SYSTEM_SUBTYPES: [&str; 2] = ["stop_hook_summary", "turn_duration"];

/// Check if a message should be excluded from the viewer.
/// For "system" type, only specific subtypes are hidden; others are shown.
#[inline]
fn is_system_message_type(message_type: &str) -> bool {
    EXCLUDED_MESSAGE_TYPES.contains(&message_type)
}

/// Check if a system message should be hidden based on its subtype
#[inline]
fn is_hidden_system_subtype(subtype: Option<&str>) -> bool {
    match subtype {
        Some(st) => HIDDEN_SYSTEM_SUBTYPES.contains(&st),
        None => true, // system messages without subtype are internal metadata
    }
}

/// Extract session rename name from a `system/local_command` message content.
/// Matches the pattern: `<local-command-stdout>Session renamed to: {name}</local-command-stdout>`
/// Returns None if the content doesn't match the rename pattern or the name is empty.
fn extract_rename_from_content(content: &serde_json::Value) -> Option<String> {
    let text = content.as_str()?;
    const PREFIX: &str = "<local-command-stdout>Session renamed to: ";
    const SUFFIX: &str = "</local-command-stdout>";
    let rest = text.strip_prefix(PREFIX)?;
    let name = rest.strip_suffix(SUFFIX)?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    Some(name.to_string())
}

/// Try to extract a rename name from a `SessionMetadataEntry`.
/// Returns `Some(name)` if the entry is a `system/local_command` rename message.
fn try_extract_rename(entry: &SessionMetadataEntry) -> Option<String> {
    if entry.message_type != "system" {
        return None;
    }
    if entry.subtype.as_deref() != Some("local_command") {
        return None;
    }
    entry.content.as_ref().and_then(extract_rename_from_content)
}

/// Try to extract a rename name from a top-level `custom-title` event, emitted by the
/// `/branch` command (a newer alternative to `/rename` for naming a session).
fn try_extract_custom_title(message_type: &str, custom_title: Option<&str>) -> Option<String> {
    if message_type != "custom-title" {
        return None;
    }
    let name = custom_title?.trim();
    if name.is_empty() {
        return None;
    }
    Some(name.to_string())
}

/// Extract Claude Code's auto-generated session title from an `ai-title` record.
pub(crate) fn try_extract_ai_title(ai_title: Option<&str>) -> Option<String> {
    let title = ai_title?.trim();
    (!title.is_empty()).then(|| title.to_string())
}

/// Derive a project display name from a real working-directory path (its leaf).
fn project_display_name_from_path(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    Path::new(trimmed)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
}

/// Fast classification of a line without full parsing
/// Returns true if the line should be counted as a valid message
#[inline]
#[allow(dead_code)] // Keep for fallback and tests
fn classify_line(line: &str, exclude_sidechain: bool) -> bool {
    if line.trim().is_empty() {
        return false;
    }

    // Fast path: try to extract just the type field
    if let Ok(classifier) = serde_json::from_str::<LineClassifier>(line) {
        // Exclude summary messages
        if classifier.message_type == "summary" {
            return false;
        }
        // Exclude system message types (progress, queue-operation, file-history-snapshot, system)
        if is_system_message_type(&classifier.message_type) {
            return false;
        }
        // Exclude meta messages (internal/command-related messages)
        if classifier.is_meta.unwrap_or(false) {
            return false;
        }
        if exclude_sidechain && classifier.is_sidechain.unwrap_or(false) {
            return false;
        }
        return true;
    }
    false
}

// Helper to check if text is a genuine user message (not system-generated)
fn is_genuine_user_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Skip XML/HTML-like tags (system messages)
    if trimmed.starts_with('<') {
        return false;
    }
    // Skip known system messages
    const SYSTEM_PHRASES: [&str; 4] = [
        "Session Cleared",
        "session cleared",
        "Caveat:",
        "Tool execution",
    ];
    for phrase in &SYSTEM_PHRASES {
        if trimmed.starts_with(phrase) {
            return false;
        }
    }
    true
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() > max_chars {
        let truncated: String = text.chars().take(max_chars).collect();
        format!("{truncated}...")
    } else {
        text.to_string()
    }
}

fn parse_timestamp_sort_key(timestamp: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(timestamp)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn session_sort_key(session: &ClaudeSession) -> i64 {
    parse_timestamp_sort_key(&session.last_message_time)
        .or_else(|| parse_timestamp_sort_key(&session.last_modified))
        .unwrap_or(0)
}

fn modified_sort_key(version: Option<FileVersion>) -> i64 {
    version.map_or(0, |v| DateTime::<Utc>::from(v.modified).timestamp_millis())
}

fn session_with_sidechain_filter(
    mut session: ClaudeSession,
    sidechain_count: usize,
    exclude: bool,
    superseded: &std::collections::HashSet<PathBuf>,
) -> Option<ClaudeSession> {
    if superseded.contains(Path::new(&session.file_path)) {
        return None;
    }
    if exclude {
        session.message_count = session.message_count.saturating_sub(sidechain_count);
        if session.message_count == 0 {
            return None;
        }
    }
    Some(session)
}

fn propagate_session_summaries(sessions: &mut [ClaudeSession]) {
    let mut summary_map: HashMap<String, String> = HashMap::new();

    for session in sessions.iter() {
        if let Some(ref summary) = session.summary {
            if !summary.is_empty() {
                summary_map.insert(session.actual_session_id.clone(), summary.clone());
            }
        }
    }

    for session in sessions.iter_mut() {
        if session.summary.is_none()
            || session
                .summary
                .as_ref()
                .is_some_and(std::string::String::is_empty)
        {
            if let Some(summary) = summary_map.get(&session.actual_session_id) {
                session.summary = Some(summary.clone());
            }
        }
    }
}

// Extract text from message content, filtering out system messages
// Falls back to extracting command name + args for command messages
fn extract_user_text(content: &serde_json::Value) -> Option<String> {
    match content {
        serde_json::Value::String(text) => {
            if is_genuine_user_text(text) {
                Some(truncate_text(text, 100))
            } else {
                // Fallback: extract command display (e.g., "/clear", "/research args")
                extract_command_display(text)
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                if let Some(item_type) = item.get("type").and_then(|v| v.as_str()) {
                    if item_type == "text" {
                        if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                            if is_genuine_user_text(text) {
                                return Some(truncate_text(text, 100));
                            }
                        }
                    }
                }
            }
            None
        }
        _ => None,
    }
}

/// Extract command name + args from command message XML tags
/// e.g., "<command-name>/research</command-name><command-args>query</command-args>"
///   → "/research query"
fn extract_command_display(text: &str) -> Option<String> {
    let mut parts = Vec::new();

    // Extract command name
    if let Some(start) = text.find("<command-name>") {
        let after = &text[start + 14..];
        if let Some(end) = after.find("</command-name>") {
            let cmd = after[..end].trim();
            if !cmd.is_empty() {
                parts.push(cmd.to_string());
            }
        }
    }

    // Extract command args
    if let Some(start) = text.find("<command-args>") {
        let after = &text[start + 14..];
        if let Some(end) = after.find("</command-args>") {
            let args = after[..end].trim();
            if !args.is_empty() {
                parts.push(args.to_string());
            }
        }
    }

    if parts.is_empty() {
        None
    } else {
        Some(truncate_text(&parts.join(" "), 100))
    }
}

/// Extract text from assistant message content for summary fallback
fn extract_assistant_text(content: &serde_json::Value) -> Option<String> {
    match content {
        serde_json::Value::String(text) => {
            let trimmed = text.trim();
            if !trimmed.is_empty() && trimmed.len() > 10 {
                Some(truncate_text(trimmed, 100))
            } else {
                None
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                if let Some(item_type) = item.get("type").and_then(|v| v.as_str()) {
                    if item_type == "text" {
                        if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() && trimmed.len() > 10 {
                                return Some(truncate_text(trimmed, 100));
                            }
                        }
                    }
                }
            }
            None
        }
        _ => None,
    }
}

enum SessionPageCandidateSource {
    Cached(Box<ClaudeSession>),
    Parse(PathBuf, Option<FileVersion>),
    KnownDropped,
}

struct SessionPageCandidate {
    path: String,
    sort_key: i64,
    source: SessionPageCandidateSource,
}

// A failed cache write must not resurrect candidates dropped on an earlier
// page. Keep only identities of failed files, never a prompt or message.
static PAGE_DROPPED_CANDIDATES: std::sync::LazyLock<
    std::sync::Mutex<lru::LruCache<String, FileVersion>>,
> = std::sync::LazyLock::new(|| {
    std::sync::Mutex::new(lru::LruCache::new(
        std::num::NonZeroUsize::new(16_384).unwrap(),
    ))
});

/// Load one page of a project's sessions.
///
/// Reads and parses session files synchronously, so it runs on the blocking
/// pool rather than holding the async runtime. This is on the path taken every
/// time a project is selected, and again on every watcher-driven refresh.
#[tauri::command]
pub async fn load_project_sessions_page(
    project_path: String,
    exclude_sidechain: Option<bool>,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<SessionPage, String> {
    tauri::async_runtime::spawn_blocking(move || {
        load_project_sessions_blocking(
            project_path,
            exclude_sidechain.unwrap_or(false),
            offset.unwrap_or(0),
            Some(
                limit
                    .unwrap_or(DEFAULT_SESSION_PAGE_LIMIT)
                    .clamp(1, MAX_SESSION_PAGE_LIMIT),
            ),
        )
    })
    .await
    .map_err(|e| format!("Task join error: {e}"))?
}

/// Use the same file validation, cache and parsing strategy for the sidebar,
/// the session-name index and full-list clients. None requests the full list.
fn load_project_sessions_blocking(
    project_path: String,
    exclude: bool,
    offset: usize,
    page_limit: Option<usize>,
) -> Result<SessionPage, String> {
    let project_path = project_path.trim().to_string();
    if project_path.is_empty() {
        return Err("project_path is required".to_string());
    }

    let project_root = Path::new(&project_path);
    if !project_root.is_absolute() {
        return Err("project_path must be an absolute path".to_string());
    }

    // Prompt-history sessions (#764) are listed beside the files; a project
    // whose folder is gone has nothing else to list.
    let prompt_sessions = super::prompt_history::project_sessions(project_root);

    // The canonical root is only used to reject symlinked files that escape
    // the project directory. Cache keys and the cache file location keep the
    // caller-provided path form so they match the entries written by
    // `load_project_sessions` (canonicalizing here would orphan that cache,
    // e.g. `/var` vs `/private/var` on macOS).
    let canonical_project_root = match project_root.canonicalize() {
        Ok(root) => root,
        Err(_) if !prompt_sessions.is_empty() => project_root.to_path_buf(),
        Err(error) => return Err(format!("Failed to resolve project_path: {error}")),
    };

    let mut cache = load_cache(&project_path);
    let mut cache_updated = false;
    // A full scan (e.g. the session-name index) can run between two pages.
    // Only a cold full scan can assign actual timestamps to unseen files
    // without changing the membership of an in-progress traversal.
    let cold_full_scan = page_limit.is_none() && cache.entries.is_empty();

    // Hide files that are a non-leaf link in some other session's resolved
    // continuation chain (see `chain.rs`) — a Claude Code auto-continuation
    // shows as one entry (the leaf, which now renders the full merged
    // history) instead of one entry per file.
    let superseded = super::chain::superseded_chain_paths(project_root);

    let mut candidates: Vec<SessionPageCandidate> = prompt_sessions
        .into_iter()
        .map(|session| SessionPageCandidate {
            path: session.file_path.clone(),
            sort_key: session_sort_key(&session),
            source: SessionPageCandidateSource::Cached(Box::new(session)),
        })
        .collect();
    let mut known_dropped_candidates = 0usize;

    // Remove cached prompt fragments of deleted transcripts only on a
    // complete directory walk. Keep entries on transient enumeration errors.
    let walk = session_files::walk_session_files(project_root);
    if walk.errors.is_empty() && !cache.entries.is_empty() {
        let present: std::collections::HashSet<_> =
            walk.files.iter().map(PathBuf::as_path).collect();
        let count = cache.entries.len();
        cache
            .entries
            .retain(|path, _| present.contains(Path::new(path)));
        cache_updated = cache.entries.len() != count;
    }
    for path in walk.files {
        if !session_files::is_regular_file(&path)
            || !path
                .canonicalize()
                .is_ok_and(|p| p.starts_with(&canonical_project_root))
        {
            continue;
        }
        let key = path.to_string_lossy().into_owned();
        let version = FileVersion::at(&path);
        let cached = cache.entries.get(&key);
        let (sort_key, source) = if let Some(entry) =
            cached.filter(|entry| Some(entry.version) == version)
        {
            let session = entry.session.clone().and_then(|session| {
                session_with_sidechain_filter(session, entry.sidechain_count, exclude, &superseded)
            });
            (
                entry.page_sort_key,
                session.map_or(SessionPageCandidateSource::KnownDropped, |session| {
                    SessionPageCandidateSource::Cached(Box::new(session))
                }),
            )
        } else {
            let mut sort_key = modified_sort_key(version);
            if let Some(entry) = cached.filter(|entry| {
                version.is_some_and(|v| v.id == entry.version.id && v.len > entry.version.len)
            }) {
                if let Some(session) = &entry.session {
                    sort_key = sort_key.max(session_sort_key(session));
                }
            }
            let dropped = version.is_some_and(|v| {
                PAGE_DROPPED_CANDIDATES
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&key)
                    == Some(&v)
            });
            let source = if dropped {
                SessionPageCandidateSource::KnownDropped
            } else {
                SessionPageCandidateSource::Parse(path, version)
            };
            (sort_key, source)
        };
        if matches!(source, SessionPageCandidateSource::KnownDropped) {
            known_dropped_candidates += 1;
        }
        candidates.push(SessionPageCandidate {
            path: key,
            sort_key,
            source,
        });
    }

    // A page's membership must be stable even for copied logs and tied mtimes.
    // Order within the returned window is still by actual conversation time.
    candidates.sort_unstable_by(|a, b| {
        b.sort_key
            .cmp(&a.sort_key)
            .then_with(|| a.path.cmp(&b.path))
    });
    let candidate_total = candidates.len();
    let limit = page_limit.unwrap_or(candidate_total);
    let page_start_offset = offset.min(candidate_total);
    let mut next_offset = page_start_offset;
    let mut newly_dropped_candidates = 0usize;
    let mut sessions: Vec<ClaudeSession> = Vec::with_capacity(limit.min(candidate_total));

    while sessions.len() < limit && next_offset < candidate_total {
        let batch_end = (next_offset + (limit - sessions.len())).min(candidate_total);
        let batch = &mut candidates[next_offset..batch_end];
        next_offset = batch_end;
        let parsed: Vec<_> = batch
            .par_iter()
            .map(|candidate| {
                let SessionPageCandidateSource::Parse(path, version) = &candidate.source else {
                    return Ok(None);
                };
                let resume = version.and_then(|v| cache.entries.get(&candidate.path)?.resume(v));
                extract_session_metadata(path, &canonical_project_root, resume)
            })
            .collect();

        for (candidate, result) in batch.iter_mut().zip(parsed) {
            let source = std::mem::replace(
                &mut candidate.source,
                SessionPageCandidateSource::KnownDropped,
            );
            match source {
                SessionPageCandidateSource::Cached(session) => sessions.push(*session),
                SessionPageCandidateSource::KnownDropped => {}
                SessionPageCandidateSource::Parse(path, before) => {
                    let Ok(result) = result else {
                        newly_dropped_candidates += 1;
                        continue;
                    };
                    // Never stamp a partial read with a later file version.
                    let stable = before.filter(|v| {
                        result.as_ref().is_none_or(|r| r.version == Some(*v))
                            && FileVersion::at(&path) == Some(*v)
                    });
                    if let Some(version) = stable {
                        let page_key = if cold_full_scan {
                            result
                                .as_ref()
                                .map_or(candidate.sort_key, |r| session_sort_key(&r.session))
                        } else {
                            candidate.sort_key
                        };
                        cache.entries.insert(
                            candidate.path.clone(),
                            CachedSessionMetadata::from_result(version, page_key, result.as_ref()),
                        );
                        cache_updated = true;
                        let mut dropped = PAGE_DROPPED_CANDIDATES
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if result.is_none() {
                            dropped.put(candidate.path.clone(), version);
                        } else {
                            dropped.pop(&candidate.path);
                        }
                    }
                    if let Some(session) = result.and_then(|r| {
                        session_with_sidechain_filter(
                            r.session,
                            r.sidechain_count,
                            exclude,
                            &superseded,
                        )
                    }) {
                        sessions.push(session);
                    } else {
                        newly_dropped_candidates += 1;
                    }
                }
            }
        }
    }

    let total = candidate_total
        .saturating_sub(known_dropped_candidates.saturating_add(newly_dropped_candidates));
    let has_more = candidates
        .iter()
        .skip(next_offset)
        .any(|candidate| !matches!(candidate.source, SessionPageCandidateSource::KnownDropped));

    sessions.sort_by_cached_key(|session| Reverse(session_sort_key(session)));
    propagate_session_summaries(&mut sessions);

    // Once this traversal is complete, a fresh one can use actual message
    // times everywhere, including for files copied with unrelated mtimes.
    if page_limit.is_some() && !has_more {
        for entry in cache.entries.values_mut() {
            if let Some(session) = &entry.session {
                let key = session_sort_key(session);
                if entry.page_sort_key != key {
                    entry.page_sort_key = key;
                    cache_updated = true;
                }
            }
        }
    }
    if cache_updated {
        cache.version = CACHE_VERSION;
        save_cache(&project_path, &cache);
    }

    Ok(SessionPage {
        sessions,
        total,
        subagent_count: None,
        offset,
        limit,
        next_offset,
        has_more,
    })
}

/// Look up one Claude session by its file path, without scanning the project.
///
/// The session list only reloads its first page, so a selected session further
/// down needs another way to tell "still there" from "deleted". This reads the
/// one file: the metadata cache entry when it is still fresh, otherwise a parse
/// of that file alone. The cache is only read, never written.
///
/// `Ok(None)` means the file is gone or has no displayable messages (after the
/// sidechain filter, as in the list). The continuation-chain hiding the list
/// applies needs a project scan, so it is not applied here.
///
/// `project_path` is trusted the same way the page loader trusts it; paths are
/// confined to it, not to known Claude roots.
pub fn find_project_session_by_path(
    project_path: &str,
    file_path: &str,
    exclude_sidechain: Option<bool>,
) -> Result<Option<ClaudeSession>, String> {
    let project_path = project_path.trim();
    if project_path.is_empty() {
        return Err("project_path is required".to_string());
    }
    let project_root = Path::new(project_path);
    if !project_root.is_absolute() {
        return Err("project_path must be an absolute path".to_string());
    }
    // A prompt-history session (#764) names no file: it is looked up in the
    // prompt log of the project's Claude root.
    if super::prompt_history::is_session_path(file_path) {
        let in_project = Path::new(file_path).parent() == Some(project_root);
        return if in_project {
            Ok(super::prompt_history::find_session(file_path))
        } else {
            Err("file_path is outside the project".to_string())
        };
    }
    let path = PathBuf::from(file_path);
    if !path.is_absolute() || path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
        return Err("file_path must be an absolute .jsonl path".to_string());
    }
    let canonical_project_root = project_root
        .canonicalize()
        .map_err(|error| format!("Failed to resolve project_path: {error}"))?;

    // Containment first, before touching the file itself: every path outside
    // the project gets this one error whether or not it exists, so the lookup
    // is not an existence oracle for arbitrary paths.
    let outside = || "file_path is outside the project".to_string();
    let parent_inside = path
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .is_some_and(|parent| parent.starts_with(&canonical_project_root));
    if !parent_inside {
        return Err(outside());
    }

    // A missing file is the one expected failure: the session was deleted.
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Failed to read session file: {error}")),
    };
    if metadata.file_type().is_symlink() {
        return Err("Session file cannot be a symlink".to_string());
    }
    // Nothing but a regular file is read: a directory named like a session
    // fails every read, and a FIFO blocks the read.
    if !metadata.is_file() {
        return Err("Session file is not a regular file".to_string());
    }
    let canonical_path = path
        .canonicalize()
        .map_err(|error| format!("Failed to resolve file_path: {error}"))?;
    if !canonical_path.starts_with(&canonical_project_root) {
        return Err(outside());
    }

    // Same cache key form as the page loader (the caller's path, not the
    // canonical one).
    let path_str = path.to_string_lossy().to_string();
    let version = FileVersion::at(&path);
    let cached = load_cache(project_path)
        .entries
        .remove(&path_str)
        .filter(|c| Some(c.version) == version);
    let (session, sidechain_count) = match cached {
        Some(cached) => (cached.session, cached.sidechain_count),
        None => match extract_session_metadata(&path, &canonical_project_root, None)
            .map_err(|error| format!("Failed to read session file: {error}"))?
        {
            Some(result) => (Some(result.session), result.sidechain_count),
            None => (None, 0),
        },
    };

    // Same filter as the page loader (a sidechain-only session is dropped when
    // sidechains are excluded). No superseded set: that needs a project scan.
    Ok(session.and_then(|session| {
        session_with_sidechain_filter(
            session,
            sidechain_count,
            exclude_sidechain.unwrap_or(false),
            &std::collections::HashSet::new(),
        )
    }))
}

/// Load every session in a project.
///
/// Same shape as the paginated variant above and the same reasoning: the work
/// is synchronous file reading and parsing, so it belongs on the blocking pool.
/// Unpaginated, so on a large project it is the longer of the two.
#[tauri::command]
pub async fn load_project_sessions(
    project_path: String,
    exclude_sidechain: Option<bool>,
) -> Result<Vec<ClaudeSession>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        load_project_sessions_blocking(project_path, exclude_sidechain.unwrap_or(false), 0, None)
            .map(|page| page.sessions)
            .unwrap_or_default()
    })
    .await
    .map_err(|e| format!("Task join error: {e}"))
}

const DERIVED_ID_PREFIX: &str = "cchv-line-";

/// Claude Code also emits records without a UUID (e.g. cost-state).
/// Identify the original bytes, before simd-json unescapes them in place.
/// Byte positions agree across readers even when some skip blank lines.
/// The file name distinguishes continuation files, without depending on
/// the project's location. Only pay for hashing on records missing an ID.
pub(super) fn derived_message_id(path: &Path, start: usize, raw: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(path.file_name().unwrap_or_default().as_encoded_bytes());
    hash.update([0]);
    // The whole-file reader keeps a final newline until another row
    // arrives. Pagination and global search always omit the delimiter.
    let raw = raw.strip_suffix(b"\n").unwrap_or(raw);
    hash.update(raw.strip_suffix(b"\r").unwrap_or(raw));
    format!("{DERIVED_ID_PREFIX}{start}-{:x}", hash.finalize())
}

/// Parse a single line into `ClaudeMessage` (with line number)
#[allow(dead_code)] // Keep for fallback and tests
fn parse_line_to_message(
    path: &Path,
    start: usize,
    line: &str,
    include_summary: bool,
) -> Option<ClaudeMessage> {
    if line.trim().is_empty() {
        return None;
    }

    let mut log_entry: RawLogEntry = serde_json::from_str(line).ok()?;
    log_entry.promote_queued_prompt();

    // Skip meta messages (internal/command-related messages)
    if log_entry.is_meta.unwrap_or(false) {
        return None;
    }

    if log_entry.message_type == "summary" {
        if !include_summary {
            return None;
        }
        let summary_text = log_entry.summary?;
        let uuid = log_entry
            .uuid
            .unwrap_or_else(|| derived_message_id(path, start, line.as_bytes()));

        return Some(ClaudeMessage {
            uuid,
            parent_uuid: log_entry.leaf_uuid,
            session_id: log_entry
                .session_id
                .unwrap_or_else(|| "unknown-session".to_string()),
            timestamp: log_entry
                .timestamp
                .unwrap_or_else(|| Utc::now().to_rfc3339()),
            message_type: "summary".to_string(),
            content: Some(serde_json::Value::String(summary_text)),
            ..Default::default()
        });
    }

    // Skip entries without session_id and timestamp
    if log_entry.session_id.is_none() && log_entry.timestamp.is_none() {
        return None;
    }

    let uuid = log_entry
        .uuid
        .unwrap_or_else(|| derived_message_id(path, start, line.as_bytes()));

    let (role, message_id, model, stop_reason, usage) = if let Some(ref msg) = log_entry.message {
        (
            Some(msg.role.clone()),
            msg.id.clone(),
            msg.model.clone(),
            msg.stop_reason.clone(),
            msg.usage.clone(),
        )
    } else {
        (None, None, None, None, None)
    };

    Some(ClaudeMessage {
        uuid,
        parent_uuid: log_entry.parent_uuid,
        session_id: log_entry
            .session_id
            .unwrap_or_else(|| "unknown-session".to_string()),
        timestamp: log_entry
            .timestamp
            .unwrap_or_else(|| Utc::now().to_rfc3339()),
        message_type: log_entry.message_type,
        content: log_entry.message.map(|m| m.content).or(log_entry.content),
        tool_use: log_entry.tool_use,
        tool_use_result: log_entry.tool_use_result,
        is_sidechain: log_entry.is_sidechain,
        usage,
        role,
        model,
        stop_reason,
        cost_usd: log_entry.cost_usd,
        duration_ms: log_entry.duration_ms,
        message_id: message_id.or(log_entry.message_id),
        snapshot: log_entry.snapshot,
        is_snapshot_update: log_entry.is_snapshot_update,
        data: log_entry.data,
        tool_use_id: log_entry.tool_use_id,
        parent_tool_use_id: log_entry.parent_tool_use_id,
        operation: log_entry.operation,
        subtype: log_entry.subtype,
        level: log_entry.level,
        hook_count: log_entry.hook_count,
        hook_infos: log_entry.hook_infos,
        stop_reason_system: log_entry.stop_reason_system,
        prevented_continuation: log_entry.prevented_continuation,
        compact_metadata: log_entry.compact_metadata,
        microcompact_metadata: log_entry.microcompact_metadata,
        ..Default::default()
    })
}

/// Parse a single line using simd-json for faster parsing
/// Returns None if the line is empty or fails to parse
fn parse_line_simd(
    path: &Path,
    start: usize,
    raw: &[u8],
    scratch: &mut Vec<u8>,
    include_summary: bool,
) -> Option<ClaudeMessage> {
    if raw
        .iter()
        .all(|&b| b == b' ' || b == b'\t' || b == b'\n' || b == b'\r')
    {
        return None;
    }

    scratch.clear();
    scratch.extend_from_slice(raw);
    let mut log_entry: RawLogEntry = simd_json::serde::from_slice(scratch).ok()?;
    log_entry.promote_queued_prompt();

    // Skip meta messages
    if log_entry.is_meta.unwrap_or(false) {
        return None;
    }

    if log_entry.message_type == "summary" {
        if !include_summary {
            return None;
        }
        let summary_text = log_entry.summary?;
        let uuid = log_entry
            .uuid
            .unwrap_or_else(|| derived_message_id(path, start, raw));

        return Some(ClaudeMessage {
            uuid,
            parent_uuid: log_entry.leaf_uuid,
            session_id: log_entry
                .session_id
                .unwrap_or_else(|| "unknown-session".to_string()),
            timestamp: log_entry.timestamp.unwrap_or_default(), // filled by fill_missing_timestamps
            message_type: "summary".to_string(),
            content: Some(serde_json::Value::String(summary_text)),
            ..Default::default()
        });
    }

    // Skip entries without session_id and timestamp
    if log_entry.session_id.is_none() && log_entry.timestamp.is_none() {
        return None;
    }

    let uuid = log_entry
        .uuid
        .unwrap_or_else(|| derived_message_id(path, start, raw));

    let (role, message_id, model, stop_reason, usage, extracted_tool_use) =
        if let Some(ref msg) = log_entry.message {
            // Try to extract tool_use from content array if not present at top level
            let extracted = if log_entry.tool_use.is_none() {
                msg.content.as_array().and_then(|arr| {
                    arr.iter()
                        .find(|item| item.get("type").and_then(|v| v.as_str()) == Some("tool_use"))
                        .cloned()
                })
            } else {
                None
            };

            (
                Some(msg.role.clone()),
                msg.id.clone(),
                msg.model.clone(),
                msg.stop_reason.clone(),
                msg.usage.clone(),
                extracted,
            )
        } else {
            (None, None, None, None, None, None)
        };

    Some(ClaudeMessage {
        uuid,
        parent_uuid: log_entry.parent_uuid,
        session_id: log_entry
            .session_id
            .unwrap_or_else(|| "unknown-session".to_string()),
        timestamp: log_entry.timestamp.unwrap_or_default(), // filled by fill_missing_timestamps
        message_type: log_entry.message_type,
        content: log_entry.message.map(|m| m.content).or(log_entry.content),
        tool_use: log_entry.tool_use.or(extracted_tool_use),
        tool_use_result: log_entry.tool_use_result,
        is_sidechain: log_entry.is_sidechain,
        usage,
        role,
        model,
        stop_reason,
        cost_usd: log_entry.cost_usd,
        duration_ms: log_entry.duration_ms,
        message_id: message_id.or(log_entry.message_id),
        snapshot: log_entry.snapshot,
        is_snapshot_update: log_entry.is_snapshot_update,
        data: log_entry.data,
        tool_use_id: log_entry.tool_use_id,
        parent_tool_use_id: log_entry.parent_tool_use_id,
        operation: log_entry.operation,
        subtype: log_entry.subtype,
        level: log_entry.level,
        hook_count: log_entry.hook_count,
        hook_infos: log_entry.hook_infos,
        stop_reason_system: log_entry.stop_reason_system,
        prevented_continuation: log_entry.prevented_continuation,
        compact_metadata: log_entry.compact_metadata,
        microcompact_metadata: log_entry.microcompact_metadata,
        ..Default::default()
    })
}

#[tauri::command]
#[allow(unsafe_code)] // Required for mmap performance optimization
pub async fn load_session_messages(session_path: String) -> Result<Vec<ClaudeMessage>, String> {
    #[cfg(debug_assertions)]
    let start_time = std::time::Instant::now();
    // A prompt-history session (#764) is read from the prompt log.
    if super::prompt_history::is_session_path(&session_path) {
        return super::prompt_history::load_messages(&session_path);
    }

    // Resolve any cross-file continuation chain (see `chain.rs`) and load
    // every file in it, oldest first, so a session that Claude Code split
    // across files after running out of context still reads as one
    // conversation. For the common case (no chain) this is just `[session_path]`.
    let chain = super::chain::resolve_session_chain(Path::new(&session_path));
    let mut messages: Vec<ClaudeMessage> = Vec::new();
    for (index, path) in chain.iter().enumerate() {
        let is_leaf = index + 1 == chain.len();
        match load_all_messages_from_file(path) {
            Ok(file_messages) => messages.extend(file_messages),
            Err(error) if is_leaf => return Err(error),
            Err(error) => {
                // A predecessor can disappear while Claude Code is rotating
                // files. Preserve the readable part of the conversation and
                // make the leaf failure fatal because it is the requested
                // session itself.
                log::warn!(
                    "Skipping unreadable predecessor in session chain {}: {error}",
                    path.display()
                );
            }
        }
    }

    #[cfg(debug_assertions)]
    {
        let elapsed = start_time.elapsed();
        eprintln!(
            "📤 [load_session_messages] {} messages across {} file(s), {}ms elapsed (simd-json + mmap optimized)",
            messages.len(),
            chain.len(),
            elapsed.as_millis()
        );
    }

    Ok(messages)
}

/// Load every viewer-visible message from a single `.jsonl` file, in order.
/// Factored out of `load_session_messages` so it can be called once per file
/// in a resolved continuation chain.
#[allow(unsafe_code)] // Required for mmap performance optimization
fn load_all_messages_from_file(session_path: &Path) -> Result<Vec<ClaudeMessage>, String> {
    // Use memory-mapped file for faster I/O
    let file = session_files::open_history_file(session_path)
        .map_err(|e| format!("Failed to open session file: {e}"))?;

    // SAFETY: We're only reading the file, and the file handle is kept open
    // for the duration of the mmap's lifetime. No concurrent modifications expected
    // as session files are append-only by Claude.
    let mmap = unsafe { Mmap::map(&file) }
        .map_err(|e| format!("Failed to memory-map session file: {e}"))?;

    // Find line boundaries efficiently using SIMD-accelerated memchr
    let line_starts = find_line_starts(&mmap);

    // Parse lines in parallel using simd-json
    let mut messages: Vec<(usize, ClaudeMessage)> = line_starts
        .par_iter()
        .enumerate()
        .map_init(Vec::new, |scratch, (line_num, &start)| {
            let end = line_starts.get(line_num + 1).map_or(mmap.len(), |&e| e - 1);
            if start >= end {
                return None;
            }

            parse_viewer_line(session_path, start, &mmap[start..end], scratch)
                .map(|msg| (line_num, msg))
        })
        .flatten_iter()
        .collect();

    // Sort by line number to maintain original order
    messages.sort_by_key(|(line_num, _)| *line_num);
    let line_at = |i: usize| {
        let end = line_starts.get(i + 1).map_or(mmap.len(), |&e| e - 1);
        &mmap[line_starts[i]..end]
    };
    fill_missing_timestamps(line_starts.len(), line_at, &mut messages);
    Ok(messages.into_iter().map(|(_, msg)| msg).collect())
}

/// One line of a Claude Code-format transcript as the viewer shows it: the
/// parsed message, or `None` for a line the viewer hides (bookkeeping
/// records, hidden system subtypes, meta lines, a summary). Shared with the
/// providers that write this format (Qoder) so their messages are built and
/// filtered exactly as Claude's are. An empty `timestamp` is left for
/// [`fill_missing_timestamps`].
pub(crate) fn parse_viewer_line(
    path: &Path,
    start: usize,
    raw: &[u8],
    scratch: &mut Vec<u8>,
) -> Option<ClaudeMessage> {
    parse_line_simd(path, start, raw, scratch, false).filter(|msg| {
        if is_system_message_type(&msg.message_type) {
            return false;
        }
        if msg.message_type == "system" {
            return !is_hidden_system_subtype(msg.subtype.as_deref());
        }
        true
    })
}

// ============================================================================
// SubAgent Session Discovery
// ============================================================================

/// Metadata for a single subagent conversation file
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SubagentSession {
    pub agent_id: String,
    pub file_path: String,
    pub message_count: usize,
    pub file_size: u64,
    pub first_message_time: Option<String>,
    pub last_message_time: Option<String>,
    pub summary: Option<String>,
    /// Task `tool_use` id that spawned this subagent, read from the sibling
    /// `agent-<id>.meta.json` (newer Claude Code format). `None` for older sessions
    /// that have no meta file; the frontend then falls back to progress messages.
    pub tool_use_id: Option<String>,
    /// Workflow run this agent belongs to (`wf_…`, the directory name under
    /// `subagents/workflows/`). `None` for regular flat subagents. Workflow
    /// agents have no `toolUseId` in their meta.json; the frontend anchors
    /// them to the spawning `Workflow` tool call via this run id instead
    /// (the `tool_result` text contains the run's transcript dir) — #449.
    pub workflow_run_id: Option<String>,
}

/// Derive the workflow run id (`wf_…`) for a subagent transcript path.
/// Returns `Some` only for the `…/subagents/workflows/<run>/agent-*.jsonl`
/// layout; flat subagents return `None`.
fn workflow_run_id_for(sa_path: &Path) -> Option<String> {
    let run_dir = sa_path.parent()?;
    let workflows_dir = run_dir.parent()?;
    if workflows_dir.file_name().and_then(|n| n.to_str()) != Some("workflows") {
        return None;
    }
    run_dir.file_name().map(|n| n.to_string_lossy().to_string())
}

/// Subagent rows for an `opencode://<project_id>/<session_id>` parent.
///
/// Each child becomes a `SubagentSession` addressed by its own
/// `opencode://` id, so clicking one in the panel opens it through the same
/// path the project list already uses. `file_size` is 0 - there is no file -
/// and `tool_use_id` is `None`, which the frontend already handles by falling
/// back to progress messages.
fn opencode_subagents(session_path: &str) -> Vec<SubagentSession> {
    let Some(rest) = session_path.strip_prefix("opencode://") else {
        return Vec::new();
    };
    let Some((project_id, session_id)) = rest.split_once('/') else {
        return Vec::new();
    };
    if !crate::utils::is_safe_storage_id(project_id)
        || !crate::utils::is_safe_storage_id(session_id)
    {
        return Vec::new();
    }

    crate::providers::opencode::load_child_sessions(project_id, session_id)
        .into_iter()
        .map(|child| SubagentSession {
            file_path: format!("opencode://{project_id}/{}", child.id),
            agent_id: child.id,
            message_count: child.message_count,
            file_size: 0,
            first_message_time: Some(child.created_at),
            last_message_time: Some(child.updated_at),
            summary: (!child.title.trim().is_empty()).then_some(child.title),
            tool_use_id: None,
            workflow_run_id: None,
        })
        .collect()
}

/// Subagent rows for a `kilo://<project_id>/<session_id>` parent. Kilo Code's
/// OpenCode-core store keeps the same child-rows-in-`SQLite` shape as
/// `OpenCode`, addressed with the `kilo://` scheme.
fn kilo_subagents(session_path: &str) -> Vec<SubagentSession> {
    let Some(rest) = session_path.strip_prefix("kilo://") else {
        return Vec::new();
    };
    let Some((project_id, session_id)) = rest.split_once('/') else {
        return Vec::new();
    };
    if !crate::utils::is_safe_storage_id(project_id)
        || !crate::utils::is_safe_storage_id(session_id)
    {
        return Vec::new();
    }

    crate::providers::kilo::load_child_sessions(project_id, session_id)
        .into_iter()
        .map(|child| SubagentSession {
            file_path: format!("kilo://{project_id}/{}", child.id),
            agent_id: child.id,
            message_count: child.message_count,
            file_size: 0,
            first_message_time: Some(child.created_at),
            last_message_time: Some(child.updated_at),
            summary: (!child.title.trim().is_empty()).then_some(child.title),
            tool_use_id: None,
            workflow_run_id: None,
        })
        .collect()
}

/// Whether `session_path` is another provider's session file: subagent
/// transcripts are kept beside Claude sessions, and beside Qoder's (which
/// writes the same `<session>/subagents/` layout), only; any other file is
/// answered with no subagents and never opened (#643).
pub(crate) fn is_other_provider_session_file(session_path: &str) -> bool {
    !session_path.contains("://")
        && !crate::commands::stats::is_claude_session_path(session_path)
        && !crate::providers::qoder::is_session_path(session_path)
}

/// Subagent rows for a `zcode://<directory>#<session_id>` parent: the
/// `subagent_child` sessions Z Code keeps in its SQLite store (#761), each
/// addressed by its own `zcode://` id so the panel opens it through the same
/// reader as any Z Code session. A path without a session id has none.
fn zcode_subagents(session_path: &str) -> Result<Vec<SubagentSession>, String> {
    let Some((directory, _)) = session_path
        .strip_prefix("zcode://")
        .and_then(|rest| rest.rsplit_once('#'))
    else {
        return Ok(Vec::new());
    };

    Ok(crate::providers::zcode::load_child_sessions(session_path)?
        .into_iter()
        .map(|child| SubagentSession {
            file_path: format!("zcode://{directory}#{}", child.id),
            agent_id: child.id,
            message_count: child.message_count,
            file_size: 0,
            first_message_time: Some(child.created_at),
            last_message_time: Some(child.updated_at),
            summary: (!child.title.trim().is_empty()).then_some(child.title),
            tool_use_id: None,
            workflow_run_id: None,
        })
        .collect())
}

/// Subagent rows for a `crush://<project_dir>#<session_id>` parent: the runs
/// `agent_dispatch` / `agentic_fetch` stored as child sessions (#848), each
/// addressed by its own `crush://` id so the panel opens it through the same
/// reader as any Crush session. The run's id ends in the spawning tool call's
/// id, which links the panel entry to that call. A path without a session id
/// has none.
fn crush_subagents(session_path: &str) -> Result<Vec<SubagentSession>, String> {
    let Some((project_dir, _)) = session_path
        .strip_prefix("crush://")
        .and_then(|rest| rest.rsplit_once('#'))
    else {
        return Ok(Vec::new());
    };

    Ok(crate::providers::crush::load_child_sessions(session_path)?
        .into_iter()
        .map(|child| SubagentSession {
            file_path: format!("crush://{project_dir}#{}", child.id),
            tool_use_id: crate::providers::crush::spawning_tool_call_id(&child.id)
                .map(str::to_string),
            agent_id: child.id,
            message_count: child.message_count,
            file_size: 0,
            first_message_time: Some(child.created_at),
            last_message_time: Some(child.updated_at),
            summary: (!child.title.trim().is_empty()).then_some(child.title),
            workflow_run_id: None,
        })
        .collect())
}

/// Subagent rows for a `zed://<thread_id>` parent: the threads its
/// `spawn_agent` calls started (#855), each addressed by its own `zed://` id
/// so the panel opens it through the same reader as any Zed thread, and
/// linked to the call whose result names it.
fn zed_subagents(session_path: &str) -> Result<Vec<SubagentSession>, String> {
    Ok(crate::providers::zed::load_subagents(session_path)?
        .into_iter()
        .map(|sub| SubagentSession {
            file_path: format!("zed://{}", sub.session.id),
            tool_use_id: sub.tool_use_id,
            agent_id: sub.session.id,
            message_count: sub.session.message_count,
            file_size: 0,
            first_message_time: Some(sub.session.created_at),
            last_message_time: Some(sub.session.updated_at),
            summary: (!sub.session.title.trim().is_empty()).then_some(sub.session.title),
            workflow_run_id: None,
        })
        .collect())
}

/// Subagent rows for a Copilot CLI / Desktop `events.jsonl`: the `task` runs
/// Copilot writes into the same file, tagged with an `agentId` (#853). Each
/// opens as `<events.jsonl>#agent=<agentId>` through the Copilot reader and
/// is linked to the `task` call that started it.
fn copilot_subagents(session_path: &str) -> Result<Vec<SubagentSession>, String> {
    Ok(crate::providers::copilot_cli::load_subagents(session_path)?
        .into_iter()
        .map(|run| SubagentSession {
            file_path: run.file_path,
            tool_use_id: run.tool_call_id,
            agent_id: run.agent_id,
            message_count: run.message_count,
            file_size: 0,
            first_message_time: run.first_message_time,
            last_message_time: run.last_message_time,
            summary: run.title,
            workflow_run_id: None,
        })
        .collect())
}

/// Returns subagent sessions for a given parent session file.
#[tauri::command]
pub async fn get_session_subagents(session_path: String) -> Result<Vec<SubagentSession>, String> {
    // OpenCode keeps subagent runs as child rows in SQLite rather than as
    // sidechain files beside the parent, so the file scan below has nothing to
    // find and the absolute-path check would reject the URI outright (#560).
    if session_path.starts_with("opencode://") {
        return Ok(opencode_subagents(&session_path));
    }

    if session_path.starts_with("kilo://") {
        return Ok(kilo_subagents(&session_path));
    }

    if session_path.starts_with("zcode://") {
        return zcode_subagents(&session_path);
    }

    if session_path.starts_with("crush://") {
        return crush_subagents(&session_path);
    }

    if session_path.starts_with("zed://") {
        return zed_subagents(&session_path);
    }

    if crate::providers::copilot_cli::is_session_path(&session_path) {
        return copilot_subagents(&session_path);
    }

    // Other providers' files, and prompt-history sessions (#764): only the
    // prompts survive, no subagent run.
    if is_other_provider_session_file(&session_path)
        || super::prompt_history::is_session_path(&session_path)
    {
        return Ok(Vec::new());
    }

    let path = PathBuf::from(&session_path);
    if !path.is_absolute() {
        // Providers that keep conversations in a database mint opaque ids
        // (`cursor://…`, `forgecode-db://…`) instead of files. They
        // have no on-disk subagent folder to scan, so no subagents is the
        // correct answer rather than a path error shown on every selection.
        if session_path.contains("://") {
            return Ok(Vec::new());
        }
        return Err("session_path must be an absolute path".to_string());
    }
    // Regular files only, never through a symlinked folder
    // (`session_files::regular_subagent_files`): a linked `<session>/` or
    // `subagents/` folder would list transcripts from outside the root.
    let subagent_files = session_files::regular_subagent_files(&path);

    if subagent_files.is_empty() {
        return Ok(Vec::new());
    }
    // Each transcript and its meta file is read inside the session's folder
    // (`session_files::open_session_file`).
    let root = session_files::own_folder(&path).map_err(|e| format!("{}: {e}", path.display()))?;

    let mut sessions: Vec<SubagentSession> = Vec::new();
    for sa_path in subagent_files {
        let file_name = sa_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();

        // Extract agent_id: "agent-acompact-35a20cf6" → "acompact-35a20cf6"
        let agent_id = file_name
            .strip_prefix("agent-")
            .unwrap_or(&file_name)
            .to_string();

        // Quick scan: first and last lines + line count
        let (file_size, message_count, first_time, last_time, summary) =
            extract_subagent_metadata(&sa_path, &root);

        // Newer Claude Code persists the spawning Task tool_use id in a sibling
        // `agent-<id>.meta.json`. Read it so multi-subagent sessions can map a click
        // to the right file (#288); older sessions have no meta file -> None.
        let meta_path = sa_path.with_file_name(format!("{file_name}.meta.json"));
        let tool_use_id = read_subagent_tool_use_id(&meta_path, &root);
        let workflow_run_id = workflow_run_id_for(&sa_path);

        sessions.push(SubagentSession {
            agent_id,
            file_path: sa_path.to_string_lossy().to_string(),
            message_count,
            file_size,
            first_message_time: first_time,
            last_message_time: last_time,
            summary,
            tool_use_id,
            workflow_run_id,
        });
    }

    // Sort by first_message_time ascending
    sessions.sort_by(|a, b| a.first_message_time.cmp(&b.first_message_time));

    Ok(sessions)
}

/// Read the `toolUseId` from a subagent's sibling `agent-<id>.meta.json`.
/// Returns `None` if the file is missing, a symlink, not a regular file,
/// unreadable, or has no non-empty `toolUseId` — all non-fatal, so a subagent
/// without a meta file still lists. It is read inside `root` like the
/// transcripts (`session_files::open_session_file`).
fn read_subagent_tool_use_id(meta_path: &Path, root: &Path) -> Option<String> {
    let (mut file, _) = session_files::open_session_file(meta_path, root).ok()?;
    let mut content = String::new();
    std::io::Read::read_to_string(&mut file, &mut content).ok()?;

    #[derive(serde::Deserialize)]
    struct SubagentMeta {
        #[serde(rename = "toolUseId")]
        tool_use_id: Option<String>,
    }

    let parsed: SubagentMeta = serde_json::from_str(&content).ok()?;
    parsed.tool_use_id.filter(|s| !s.is_empty())
}

/// Metadata extraction from a subagent JSONL file, read inside `root`.
///
/// Scans all lines to count messages, extract first/last timestamps, and find
/// the first user message content as a summary. Only lines the viewer shows
/// count (`is_viewer_visible_line`, sidechain lines included, since every
/// conversation line of a subagent transcript is one), so the "N messages"
/// label matches what opening the transcript loads. The size is the opened
/// file's own; a file that cannot be opened lists as empty.
fn extract_subagent_metadata(
    path: &PathBuf,
    root: &Path,
) -> (u64, usize, Option<String>, Option<String>, Option<String>) {
    let Ok((file, metadata)) = session_files::open_session_file(path, root) else {
        return (0, 0, None, None, None);
    };
    let reader = std::io::BufReader::new(file);
    let mut message_count: usize = 0;
    let mut first_time: Option<String> = None;
    let mut last_time: Option<String> = None;
    let mut summary: Option<String> = None;

    for line in session_lines(reader) {
        if line.trim().is_empty() {
            continue;
        }

        // Parse only the fields we need with a minimal struct
        #[derive(serde::Deserialize)]
        struct MinimalEntry {
            timestamp: Option<String>,
            #[serde(rename = "sessionId")]
            session_id: Option<String>,
            #[serde(rename = "type")]
            msg_type: Option<String>,
            subtype: Option<String>,
            #[serde(rename = "isSidechain")]
            is_sidechain: Option<bool>,
            #[serde(rename = "isMeta")]
            is_meta: Option<bool>,
            message: Option<MinimalMessage>,
        }
        #[derive(serde::Deserialize)]
        struct MinimalMessage {
            role: Option<String>,
            content: Option<serde_json::Value>,
        }

        if let Ok(entry) = serde_json::from_str::<MinimalEntry>(&line) {
            let visible = entry.msg_type.as_deref().is_some_and(|msg_type| {
                is_viewer_visible_line(
                    msg_type,
                    entry.subtype.as_deref(),
                    entry.is_sidechain,
                    entry.is_meta,
                    entry.session_id.is_some() || entry.timestamp.is_some(),
                    false,
                )
            });
            if !visible {
                continue;
            }
            message_count += 1;

            if let Some(ref ts) = entry.timestamp {
                if first_time.is_none() {
                    first_time = Some(ts.clone());
                }
                last_time = Some(ts.clone());
            }

            // Extract summary from first user message content
            if summary.is_none() && entry.msg_type.as_deref() == Some("user") {
                if let Some(msg) = &entry.message {
                    if msg.role.as_deref() == Some("user") {
                        let text = match &msg.content {
                            Some(serde_json::Value::String(s)) => Some(s.clone()),
                            Some(serde_json::Value::Array(arr)) => arr.iter().find_map(|item| {
                                item.get("text").and_then(|t| t.as_str()).map(String::from)
                            }),
                            _ => None,
                        };
                        if let Some(t) = text {
                            let truncated: String = t.chars().take(100).collect();
                            summary = Some(truncated);
                        }
                    }
                }
            }
        }
    }

    (
        metadata.len(),
        message_count,
        first_time,
        last_time,
        summary,
    )
}

/// Shared viewer-visibility rules for a classified JSONL line.
/// Must stay in sync with the filtering in `load_session_messages`.
///
/// `has_session_or_timestamp`: whether the line carries `sessionId` or
/// `timestamp`. The parser drops a line with neither (a forked agent's
/// `fork-context-ref`, for one), so counting it would leave a total that no
/// page can reach, and `has_more` would stay true (#768).
pub(crate) fn is_viewer_visible_line(
    message_type: &str,
    subtype: Option<&str>,
    is_sidechain: Option<bool>,
    is_meta: Option<bool>,
    has_session_or_timestamp: bool,
    exclude_sidechain: bool,
) -> bool {
    if !has_session_or_timestamp {
        return false;
    }
    if message_type == "summary" {
        return false;
    }
    if is_system_message_type(message_type) {
        return false;
    }
    if message_type == "system" && is_hidden_system_subtype(subtype) {
        return false;
    }
    if is_meta.unwrap_or(false) {
        return false;
    }
    if exclude_sidechain && is_sidechain.unwrap_or(false) {
        return false;
    }
    true
}

/// Fast line classifier for simd-json (mutable slice)
fn classify_line_fast(line: &[u8], exclude_sidechain: bool) -> bool {
    classify_line_with_buffer(line, exclude_sidechain, &mut Vec::new())
}

pub(super) fn classify_line_with_buffer(
    line: &[u8],
    exclude_sidechain: bool,
    scratch: &mut Vec<u8>,
) -> bool {
    if line
        .iter()
        .all(|&b| b == b' ' || b == b'\t' || b == b'\n' || b == b'\r')
    {
        return false;
    }

    // Try fast simd-json parsing with minimal struct
    scratch.clear();
    scratch.extend_from_slice(line);
    if let Ok(classifier) = simd_json::serde::from_slice::<LineClassifier>(scratch) {
        return is_viewer_visible_line(
            &classifier.message_type,
            classifier.subtype.as_deref(),
            classifier.is_sidechain,
            classifier.is_meta,
            classifier.session_id.is_some() || classifier.timestamp.is_some(),
            exclude_sidechain,
        );
    }
    false
}

/// Whether one raw JSONL line is a message the viewer shows, by the same
/// classifier the paginated loader counts with. Shared with the archive
/// counts so an archived session or subagent reports the messages opening it
/// would show (#773). `exclude_sidechain` mirrors the viewer's sidechain
/// filter: a main session hides sidechain lines by default, while every
/// conversation line of a subagent transcript is one and must count.
pub(crate) fn is_viewer_visible_jsonl_line(line: &str, exclude_sidechain: bool) -> bool {
    classify_line_fast(line.as_bytes(), exclude_sidechain)
}

/// Find a UUID in exactly the same pre-merge index space as pagination.
/// A reference to the UUID in a tool payload or parent field is not a hit.
pub fn get_session_message_offset(
    session_path: String,
    message_uuid: String,
    exclude_sidechain: Option<bool>,
) -> Result<Option<usize>, String> {
    if super::prompt_history::is_session_path(&session_path) {
        return super::prompt_history::message_offset(&session_path, &message_uuid);
    }
    #[derive(serde::Deserialize)]
    struct MessageId {
        uuid: String,
    }

    let exclude = exclude_sidechain.unwrap_or(false);
    let chain = super::chain::resolve_session_chain(Path::new(&session_path));
    let derived_start = message_uuid
        .strip_prefix(DERIVED_ID_PREFIX)
        .and_then(|s| s.split_once('-'))
        .and_then(|(start, _)| start.parse::<usize>().ok());
    let needle = memchr::memmem::Finder::new(message_uuid.as_bytes());
    let mut newer = 0;
    for (i, path) in chain.iter().rev().enumerate() {
        let (data, index) = match super::message_index::open(path, exclude) {
            Ok(opened) => opened,
            Err(e) if i == 0 => return Err(e),
            Err(_) => continue, // Same unreadable predecessors skipped by the page reader.
        };
        // Resolve a derived ID directly in the filtered index. Validate the
        // original bytes to reject stale rows and unrelated predecessors.
        // On a miss still look for a real UUID with the same spelling.
        if let Some(pos) = derived_start.and_then(|start| {
            index
                .visible
                .binary_search_by_key(&start, |&line| index.ranges[line].0)
                .ok()
        }) {
            let (start, end) = index.ranges[index.visible[pos]];
            if parse_viewer_line(path, start, &data[start..end], &mut Vec::new())
                .is_some_and(|row| row.uuid == message_uuid)
            {
                return Ok(Some(newer + index.visible.len() - 1 - pos));
            }
        }
        for (position, &line) in index.visible.iter().rev().enumerate() {
            let (start, end) = index.ranges[line];
            let raw = &data[start..end];
            // Escaped UUIDs must still be decoded, even on a raw miss.
            if (needle.find(raw).is_some() || memchr::memchr(b'\\', raw).is_some())
                && serde_json::from_slice::<MessageId>(raw).is_ok_and(|id| id.uuid == message_uuid)
            {
                return Ok(Some(newer + position));
            }
        }
        newer += index.visible.len();
    }
    Ok(None)
}

/// Load a chat-style window of messages from a SINGLE file (the pre-chain
/// pagination algorithm). `offset_from_end` counts classified lines already
/// consumed from the newest end of this file.
///
/// A classified line that fails the full parse is still consumed. Advance
/// by that count even if the page yielded no messages (#771).
fn load_message_window_from_file(
    session_path: &Path,
    offset_from_end: usize,
    limit: usize,
    exclude: bool,
) -> Result<MessagePage, String> {
    let (mmap, index) = super::message_index::open(session_path, exclude)?;
    let line_ranges = &index.ranges;
    let valid_indices = &index.visible;
    let total_count = valid_indices.len();
    let remaining_messages = total_count.saturating_sub(offset_from_end);
    let messages_to_load = limit.min(remaining_messages);
    let start_idx = remaining_messages - messages_to_load;
    let end_idx = remaining_messages;

    let target_indices = &valid_indices[start_idx..end_idx];
    let mut parsed: Vec<(usize, ClaudeMessage)> = target_indices
        .par_iter()
        .map_init(Vec::new, |scratch, &range_idx| {
            let (start, end) = line_ranges[range_idx];
            let msg = parse_line_simd(session_path, start, &mmap[start..end], scratch, false)?;
            Some((range_idx, msg))
        })
        .flatten_iter()
        .collect();

    parsed.sort_by_key(|(line_num, _)| *line_num);
    let line_at = |i: usize| {
        let (start, end) = line_ranges[i];
        &mmap[start..end]
    };
    fill_missing_timestamps(line_ranges.len(), line_at, &mut parsed);
    let messages: Vec<ClaudeMessage> = parsed.into_iter().map(|(_, msg)| msg).collect();

    let next_offset = offset_from_end + messages_to_load;
    let max_page = crate::commands::multi_provider::MAX_MESSAGE_PAGE_LIMIT;
    if offset_from_end <= max_page && next_offset > max_page {
        index.remember_prefix(&mmap);
    }
    Ok(MessagePage {
        messages,
        total_count,
        has_more: next_offset < total_count,
        next_offset,
        revision: Some(index.revision.clone()),
    })
}

/// Count viewer-visible messages without decoding the page payload.
fn count_valid_messages_in_file(session_path: &Path, exclude: bool) -> Result<usize, String> {
    let (_, index) = super::message_index::open(session_path, exclude)?;
    Ok(index.visible.len())
}

#[tauri::command]
pub async fn load_session_messages_paginated(
    session_path: String,
    offset: usize,
    limit: usize,
    exclude_sidechain: Option<bool>,
) -> Result<MessagePage, String> {
    tauri::async_runtime::spawn_blocking(move || {
        load_session_messages_paginated_blocking(session_path, offset, limit, exclude_sidechain)
    })
    .await
    .map_err(|e| format!("Task join error: {e}"))?
}

fn load_session_messages_paginated_blocking(
    session_path: String,
    offset: usize,
    limit: usize,
    exclude_sidechain: Option<bool>,
) -> Result<MessagePage, String> {
    #[cfg(debug_assertions)]
    let start_time = std::time::Instant::now();

    // A prompt-history session (#764): no sidechain to exclude.
    if super::prompt_history::is_session_path(&session_path) {
        return super::prompt_history::message_page(&session_path, offset, limit);
    }

    let exclude = exclude_sidechain.unwrap_or(false);
    let chain = super::chain::resolve_session_chain(Path::new(&session_path));

    // `offset`, `next_offset` and `total_count` all count classified lines
    // (see `MessagePage`). `next_offset` advances by the lines a page
    // consumed, not the messages it returned: a line that passes the fast
    // classifier but fails the full parse still moves the cursor, so paging
    // always terminates and never repeats a window (#771).
    let page = if chain.len() <= 1 {
        load_message_window_from_file(Path::new(&session_path), offset, limit, exclude)?
    } else {
        // Chained session: walk the files newest -> oldest, consuming the
        // requested chat-style window, then present them oldest -> newest.
        let mut skip = offset;
        let mut remaining = limit;
        let mut consumed_total = 0usize;
        let mut chunks: Vec<Vec<ClaudeMessage>> = Vec::new();
        let mut total_count = 0usize;

        for idx in (0..chain.len()).rev() {
            let is_leaf = idx + 1 == chain.len();
            // Keep scanning older files after the requested page is full so
            // total_count remains exact, but pass limit=0 to avoid parsing
            // message payloads a second time.
            let requested_limit = if remaining == 0 { 0 } else { remaining };
            let requested_offset = if remaining == 0 { 0 } else { skip };
            let result = load_message_window_from_file(
                &chain[idx],
                requested_offset,
                requested_limit,
                exclude,
            );
            let file_page = match result {
                Ok(result) => result,
                Err(error) if is_leaf => return Err(error),
                Err(error) => {
                    log::warn!(
                        "Skipping unreadable predecessor in paginated session chain {}: {error}",
                        chain[idx].display()
                    );
                    continue;
                }
            };

            let file_total = file_page.total_count;
            let consumed = file_page.next_offset - requested_offset;
            total_count += file_total;
            if remaining == 0 {
                continue;
            }
            if skip >= file_total {
                skip -= file_total;
                continue;
            }
            remaining -= consumed;
            consumed_total += consumed;
            chunks.push(file_page.messages);
            skip = 0;
        }

        chunks.reverse();
        let messages: Vec<ClaudeMessage> = chunks.into_iter().flatten().collect();
        let next_offset = offset + consumed_total;
        MessagePage {
            revision: None,
            messages,
            total_count,
            has_more: next_offset < total_count,
            next_offset,
        }
    };

    #[cfg(debug_assertions)]
    {
        let elapsed = start_time.elapsed();
        eprintln!("📊 load_session_messages_paginated performance: {}/{} messages across {} file(s), {}ms elapsed (simd-json + mmap)",
                 page.messages.len(), page.total_count, chain.len(), elapsed.as_millis());
    }

    crate::commands::watcher::recent::viewed(&session_path);
    Ok(page)
}

#[tauri::command]
pub async fn get_session_message_count(
    session_path: String,
    exclude_sidechain: Option<bool>,
) -> Result<usize, String> {
    tauri::async_runtime::spawn_blocking(move || {
        get_session_message_count_blocking(session_path, exclude_sidechain)
    })
    .await
    .map_err(|e| format!("Task join error: {e}"))?
}

fn get_session_message_count_blocking(
    session_path: String,
    exclude_sidechain: Option<bool>,
) -> Result<usize, String> {
    if super::prompt_history::is_session_path(&session_path) {
        return super::prompt_history::load_messages(&session_path).map(|messages| messages.len());
    }
    let exclude = exclude_sidechain.unwrap_or(false);
    let chain = super::chain::resolve_session_chain(Path::new(&session_path));

    let mut total = 0usize;
    for (index, path) in chain.iter().enumerate() {
        let is_leaf = index + 1 == chain.len();
        match count_valid_messages_in_file(path, exclude) {
            Ok(file_total) => total += file_total,
            Err(error) if is_leaf => return Err(error),
            Err(error) => {
                log::warn!(
                    "Skipping unreadable predecessor in session count chain {}: {error}",
                    path.display()
                );
            }
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::path::PathBuf;
    use std::time::SystemTime;
    use tempfile::TempDir;

    fn create_test_jsonl_file(dir: &TempDir, filename: &str, content: &str) -> PathBuf {
        let file_path = dir.path().join(filename);
        let mut file = File::create(&file_path).unwrap();
        file.write_all(content.as_bytes()).unwrap();
        file_path
    }

    fn create_sample_user_message(uuid: &str, session_id: &str, content: &str) -> String {
        format!(
            r#"{{"uuid":"{uuid}","sessionId":"{session_id}","timestamp":"2025-06-26T10:00:00Z","type":"user","message":{{"role":"user","content":"{content}"}}}}"#
        )
    }

    fn create_sample_user_message_at(
        uuid: &str,
        session_id: &str,
        timestamp: &str,
        content: &str,
    ) -> String {
        format!(
            r#"{{"uuid":"{uuid}","sessionId":"{session_id}","timestamp":"{timestamp}","type":"user","message":{{"role":"user","content":"{content}"}}}}"#
        )
    }

    fn create_sample_assistant_message(uuid: &str, session_id: &str, content: &str) -> String {
        format!(
            r#"{{"uuid":"{uuid}","sessionId":"{session_id}","timestamp":"2025-06-26T10:01:00Z","type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"{content}"}}],"id":"msg_123","model":"claude-opus-4-20250514","usage":{{"input_tokens":100,"output_tokens":50}}}}}}"#
        )
    }

    fn create_sample_summary_message(summary: &str) -> String {
        format!(r#"{{"type":"summary","summary":"{summary}","leafUuid":"leaf-123"}}"#)
    }

    fn create_sample_ai_title_message(session_id: &str, title: &str) -> String {
        format!(r#"{{"type":"ai-title","aiTitle":"{title}","sessionId":"{session_id}"}}"#)
    }

    async fn load_single_session(content: &str) -> ClaudeSession {
        let temp_dir = TempDir::new().unwrap();
        std::fs::write(temp_dir.path().join("test.jsonl"), content).unwrap();
        let mut sessions =
            load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
                .await
                .unwrap();
        assert_eq!(sessions.len(), 1);
        sessions.remove(0)
    }

    #[tokio::test]
    async fn test_load_session_messages_excludes_ai_title() {
        let temp_dir = TempDir::new().unwrap();
        let content = format!(
            "{}\n{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello"),
            create_sample_ai_title_message("session-1", "AI title"),
            create_sample_assistant_message("uuid-2", "session-1", "Hi!"),
        );
        let file_path = create_test_jsonl_file(&temp_dir, "test.jsonl", &content);

        let messages = load_session_messages(file_path.to_string_lossy().to_string())
            .await
            .unwrap();
        let types: Vec<&str> = messages.iter().map(|m| m.message_type.as_str()).collect();
        assert_eq!(types, vec!["user", "assistant"]);
    }

    /// A message typed while Claude Code is working is an `attachment` line
    /// (#815): it loads as a user message with its text; a queued task
    /// notification is not user input and stays an attachment.
    #[tokio::test]
    async fn test_load_session_messages_shows_queued_prompt_as_user() {
        let temp_dir = TempDir::new().unwrap();
        let queued = r#"{"type":"attachment","uuid":"q1","parentUuid":"uuid-2","sessionId":"session-1","timestamp":"2025-06-26T10:01:30Z","attachment":{"type":"queued_command","prompt":"also check database B","commandMode":"prompt","origin":{"kind":"human"},"humanTurn":true}}"#;
        let notification = r#"{"type":"attachment","uuid":"q2","parentUuid":"q1","sessionId":"session-1","timestamp":"2025-06-26T10:01:40Z","attachment":{"type":"queued_command","prompt":"<task-notification>done</task-notification>","commandMode":"task-notification"}}"#;
        let content = format!(
            "{}\n{}\n{queued}\n{notification}\n",
            create_sample_user_message("uuid-1", "session-1", "check database A"),
            create_sample_assistant_message("uuid-2", "session-1", "Checking"),
        );
        let file_path = create_test_jsonl_file(&temp_dir, "test.jsonl", &content);

        let messages = load_session_messages(file_path.to_string_lossy().to_string())
            .await
            .unwrap();
        let types: Vec<&str> = messages.iter().map(|m| m.message_type.as_str()).collect();
        assert_eq!(types, vec!["user", "assistant", "user", "attachment"]);
        let queued = &messages[2];
        assert_eq!(queued.uuid, "q1");
        assert_eq!(queued.role.as_deref(), Some("user"));
        assert_eq!(
            queued.content,
            Some(serde_json::json!("also check database B"))
        );
        assert_eq!(messages[3].content, None);
    }

    /// Claude Code (2.1.302 and later) request bookkeeping: one `api-request-shape`,
    /// two `api-request-blob` and one `api-request` record. The key sets match real
    /// transcripts. None of the records carries `isSidechain`, not even in a subagent
    /// transcript, and a blob's `message` has the shape of a conversation message.
    fn create_sample_api_request_records(session_id: &str, agent_id: Option<&str>) -> String {
        let agent = agent_id.map_or(String::new(), |id| format!(r#","agentId":"{id}""#));
        [
            format!(
                r#"{{"type":"api-request-shape","sessionId":"{session_id}"{agent},"shapeHash":"s1","timestamp":"2025-06-26T10:00:30Z","version":"2.1.319","shape":{{"system":[]}}}}"#
            ),
            format!(
                r#"{{"type":"api-request-blob","sessionId":"{session_id}"{agent},"hash":"h1","message":{{"role":"user","content":"Hello"}}}}"#
            ),
            format!(
                r#"{{"type":"api-request-blob","sessionId":"{session_id}"{agent},"hash":"h2","message":{{"role":"assistant","content":[{{"type":"text","text":"Hi!"}}]}}}}"#
            ),
            format!(
                r#"{{"type":"api-request","sessionId":"{session_id}"{agent},"id":"req-1","timestamp":"2025-06-26T10:00:30Z","version":"2.1.319","querySource":"repl_main_thread","shapeHash":"s1","params":{{}},"keep":0,"tail":["h1","h2"],"cacheControl":{{}},"requestDigest":"d1"}}"#
            ),
        ]
        .join("\n")
    }

    /// A subagent transcript as Claude Code writes it: every conversation line is a
    /// sidechain line, and the request records interleave with them.
    fn create_sample_subagent_transcript(session_id: &str, agent_id: &str) -> String {
        format!(
            r#"{{"uuid":"sub-1","sessionId":"{session_id}","agentId":"{agent_id}","timestamp":"2025-06-26T10:02:00Z","type":"user","isSidechain":true,"message":{{"role":"user","content":"Subtask"}}}}
{records}
{{"uuid":"sub-2","sessionId":"{session_id}","agentId":"{agent_id}","timestamp":"2025-06-26T10:03:00Z","type":"assistant","isSidechain":true,"message":{{"role":"assistant","content":[{{"type":"text","text":"Done"}}],"id":"msg_sub","model":"claude-opus-4-20250514","usage":{{"input_tokens":10,"output_tokens":5}}}}}}
"#,
            records = create_sample_api_request_records(session_id, Some(agent_id)),
        )
    }

    fn create_sample_session_with_api_requests(session_id: &str) -> String {
        format!(
            "{}\n{}\n{}\n",
            create_sample_user_message("uuid-1", session_id, "Hello"),
            create_sample_api_request_records(session_id, None),
            create_sample_assistant_message("uuid-2", session_id, "Hi!"),
        )
    }

    /// A project folder holding one session and one of its subagent transcripts at
    /// `<session>/subagents/agent-<id>.jsonl`, the layout Claude Code writes.
    fn create_project_with_subagent_transcript() -> TempDir {
        let temp_dir = TempDir::new().unwrap();
        std::fs::write(
            temp_dir.path().join("session-1.jsonl"),
            create_sample_session_with_api_requests("session-1"),
        )
        .unwrap();
        let subagents = temp_dir.path().join("session-1").join("subagents");
        std::fs::create_dir_all(&subagents).unwrap();
        std::fs::write(
            subagents.join("agent-a1.jsonl"),
            create_sample_subagent_transcript("session-1", "a1"),
        )
        .unwrap();
        temp_dir
    }

    #[tokio::test]
    async fn test_api_request_records_are_not_viewer_messages() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = create_test_jsonl_file(
            &temp_dir,
            "test.jsonl",
            &create_sample_session_with_api_requests("session-1"),
        );
        let file_path = file_path.to_string_lossy().to_string();

        let messages = load_session_messages(file_path.clone()).await.unwrap();
        let types: Vec<&str> = messages.iter().map(|m| m.message_type.as_str()).collect();
        assert_eq!(types, vec!["user", "assistant"]);

        let page = load_session_messages_paginated(file_path, 0, 10, None)
            .await
            .unwrap();
        assert_eq!(page.total_count, 2);
    }

    #[tokio::test]
    async fn test_api_request_records_are_not_counted() {
        let content = create_sample_session_with_api_requests("session-1");
        let session = load_single_session(&content).await;
        assert_eq!(session.message_count, 2);

        let temp_dir = TempDir::new().unwrap();
        let file_path = create_test_jsonl_file(&temp_dir, "test.jsonl", &content);
        let count = get_session_message_count(file_path.to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(count, 2);
    }

    /// #735: with the sidechain filter on, a subagent transcript must not be listed
    /// as a session of its own just because its request records lack `isSidechain`.
    #[tokio::test]
    async fn test_sidechain_filter_hides_subagent_transcript_with_api_request_records() {
        let temp_dir = create_project_with_subagent_transcript();
        let project_path = temp_dir.path().to_string_lossy().to_string();

        // The fixture is reachable: without the filter both files are listed.
        let all = load_project_sessions(project_path.clone(), None)
            .await
            .unwrap();
        assert_eq!(all.len(), 2);

        let filtered = load_project_sessions(project_path.clone(), Some(true))
            .await
            .unwrap();
        assert_eq!(filtered.len(), 1);
        assert!(filtered[0].file_path.ends_with("session-1.jsonl"));
        assert_eq!(filtered[0].message_count, 2);

        let page = load_project_sessions_page(project_path, Some(true), Some(0), Some(10))
            .await
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.sessions.len(), 1);
    }

    /// A metadata cache written before request records were excluded holds their
    /// counts. It must be reparsed rather than trusted, or every subagent transcript
    /// it lists stays listed until the file changes.
    #[tokio::test]
    async fn test_cache_from_before_api_request_exclusion_is_reparsed() {
        let temp_dir = create_project_with_subagent_transcript();
        let project_path = temp_dir.path().to_string_lossy().to_string();
        load_project_sessions(project_path.clone(), Some(true))
            .await
            .unwrap();

        // Rewrite the cache as the previous version left it: version 12, and the
        // subagent transcript's count including its four request records.
        let cache_path = temp_dir.path().join(".session_cache.json");
        let mut cache: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cache_path).unwrap()).unwrap();
        cache["version"] = serde_json::json!(12);
        let entries = cache["entries"].as_object_mut().unwrap();
        let (_, subagent_entry) = entries
            .iter_mut()
            .find(|(path, _)| path.contains("agent-a1.jsonl"))
            .expect("the subagent transcript is cached");
        let count = subagent_entry["session"]["message_count"].as_u64().unwrap();
        subagent_entry["session"]["message_count"] = serde_json::json!(count + 4);
        std::fs::write(&cache_path, serde_json::to_string(&cache).unwrap()).unwrap();

        let filtered = load_project_sessions(project_path, Some(true))
            .await
            .unwrap();
        assert_eq!(filtered.len(), 1);
        assert!(filtered[0].file_path.ends_with("session-1.jsonl"));
    }

    /// The subagent list labels each transcript "N messages", and the Inspector
    /// shows the same count after opening it. It must match what the viewer then
    /// loads, so request records are not counted here either.
    #[tokio::test]
    #[serial_test::serial]
    async fn test_subagent_message_count_matches_viewer() {
        let _home = crate::test_utils::SandboxHome::new();
        let temp_dir = create_project_with_subagent_transcript();
        let session_path = temp_dir.path().join("session-1.jsonl");

        let subagents = get_session_subagents(session_path.to_string_lossy().to_string())
            .await
            .unwrap();
        assert_eq!(subagents.len(), 1);

        // Every line of a subagent transcript is a sidechain line, so the viewer
        // opens it with the sidechain filter off.
        let page = load_session_messages_paginated(subagents[0].file_path.clone(), 0, 10, None)
            .await
            .unwrap();
        assert_eq!(page.total_count, 2);
        assert_eq!(subagents[0].message_count, page.total_count);
    }

    /// A forked agent's transcript opens with a `fork-context-ref` record, which has
    /// neither `sessionId` nor `timestamp`. The parser drops such lines, so the
    /// subagent count must not include them.
    #[tokio::test]
    #[serial_test::serial]
    async fn test_subagent_message_count_skips_lines_the_parser_drops() {
        let _home = crate::test_utils::SandboxHome::new();
        let temp_dir = create_project_with_subagent_transcript();
        let session_path = temp_dir.path().join("session-1.jsonl");
        let agent_path = temp_dir
            .path()
            .join("session-1")
            .join("subagents")
            .join("agent-a1.jsonl");
        // Key set copied from real forked-agent transcripts; values are invented.
        let fork_ref = r#"{"type":"fork-context-ref","agentId":"a1","parentSessionId":"session-1","parentLastUuid":"uuid-2","contextLength":2}"#;
        let transcript = std::fs::read_to_string(&agent_path).unwrap();
        std::fs::write(&agent_path, format!("{fork_ref}\n{transcript}")).unwrap();

        let subagents = get_session_subagents(session_path.to_string_lossy().to_string())
            .await
            .unwrap();
        let loaded = load_session_messages(agent_path.to_string_lossy().to_string())
            .await
            .unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(subagents[0].message_count, loaded.len());

        // The paginated loader and the count API must agree. A total that counts
        // the dropped line left `has_more` true forever: each "load earlier" page
        // read only that line, parsed nothing, and kept the same offset.
        let agent = agent_path.to_string_lossy().to_string();
        let page = load_session_messages_paginated(agent.clone(), 0, 10, None)
            .await
            .unwrap();
        assert_eq!(page.messages.len(), 2);
        assert_eq!(page.total_count, 2);
        assert!(!page.has_more);
        assert_eq!(get_session_message_count(agent, None).await.unwrap(), 2);
    }

    /// The fast classifier checks only that `sessionId` or `timestamp` is present.
    /// A JSON `null` must read as absent, as it does for the parser's
    /// `Option<String>`, or such a line would be counted but never load.
    #[test]
    fn test_classify_line_fast_requires_session_id_or_timestamp() {
        let fast = |line: &str| classify_line_fast(line.as_bytes(), false);
        assert!(fast(r#"{"type":"user","sessionId":"s"}"#));
        assert!(fast(
            r#"{"type":"user","timestamp":"2025-06-26T10:00:00Z"}"#
        ));
        assert!(!fast(r#"{"type":"user"}"#));
        assert!(!fast(
            r#"{"type":"user","sessionId":null,"timestamp":null}"#
        ));
        assert!(!fast(
            r#"{"type":"fork-context-ref","agentId":"a1","parentSessionId":"s","parentLastUuid":"u","contextLength":2}"#
        ));
    }

    #[tokio::test]
    async fn test_ai_title_beats_first_user_message_and_is_not_counted() {
        // ai-title after metadata is complete (fast-counting phase), repeated as Claude Code does.
        let content = format!(
            "{}\n{}\n{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello"),
            create_sample_assistant_message("uuid-2", "session-1", "Hi!"),
            create_sample_ai_title_message("session-1", "Fix login bug"),
            create_sample_ai_title_message("session-1", "Fix login bug"),
        );
        let session = load_single_session(&content).await;
        assert_eq!(session.summary, Some("Fix login bug".to_string()));
        assert_eq!(session.message_count, 2);
        assert!(!session.is_renamed);
    }

    #[tokio::test]
    async fn test_ai_title_in_metadata_phase_beats_legacy_summary() {
        let content = format!(
            "{}\n{}\n{}\n",
            create_sample_summary_message("Legacy summary"),
            create_sample_ai_title_message("session-1", "AI title"),
            create_sample_user_message("uuid-1", "session-1", "Hello"),
        );
        let session = load_single_session(&content).await;
        assert_eq!(session.summary, Some("AI title".to_string()));
        assert_eq!(session.message_count, 1);
    }

    #[tokio::test]
    async fn test_last_ai_title_wins() {
        let content = format!(
            "{}\n{}\n{}\n",
            create_sample_ai_title_message("session-1", "First title"),
            create_sample_user_message("uuid-1", "session-1", "Hello"),
            create_sample_ai_title_message("session-1", "Second title"),
        );
        let session = load_single_session(&content).await;
        assert_eq!(session.summary, Some("Second title".to_string()));
    }

    #[tokio::test]
    async fn test_custom_rename_beats_ai_title() {
        let content = format!(
            "{}\n{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello"),
            r#"{"type":"custom-title","customTitle":"My name","sessionId":"session-1"}"#,
            create_sample_ai_title_message("session-1", "AI title"),
        );
        let session = load_single_session(&content).await;
        assert_eq!(session.summary, Some("My name".to_string()));
        assert!(session.is_renamed);
    }

    #[tokio::test]
    async fn test_ai_title_appended_after_cache_replaces_fallback_title() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(
            &file_path,
            format!(
                "{}\n",
                create_sample_user_message("uuid-1", "session-1", "Hello")
            ),
        )
        .unwrap();
        let project = temp_dir.path().to_string_lossy().to_string();

        let first = load_project_sessions(project.clone(), None).await.unwrap();
        assert_eq!(first[0].summary, Some("Hello".to_string()));

        // Incremental parse picks up an appended ai-title
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&file_path)
            .unwrap();
        writeln!(
            file,
            "{}",
            create_sample_ai_title_message("session-1", "AI title")
        )
        .unwrap();
        drop(file);
        let second = load_project_sessions(project.clone(), None).await.unwrap();
        assert_eq!(second[0].summary, Some("AI title".to_string()));
        assert_eq!(second[0].message_count, 1);

        // An unrelated append keeps the cached ai-title
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&file_path)
            .unwrap();
        writeln!(
            file,
            "{}",
            create_sample_assistant_message("uuid-2", "session-1", "More")
        )
        .unwrap();
        drop(file);
        let third = load_project_sessions(project, None).await.unwrap();
        assert_eq!(third[0].summary, Some("AI title".to_string()));
        assert_eq!(third[0].message_count, 2);
    }

    #[tokio::test]
    async fn test_load_session_messages_basic() {
        let temp_dir = TempDir::new().unwrap();

        let content = format!(
            "{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello"),
            create_sample_assistant_message("uuid-2", "session-1", "Hi there!")
        );

        let file_path = create_test_jsonl_file(&temp_dir, "test.jsonl", &content);

        let result = load_session_messages(file_path.to_string_lossy().to_string()).await;

        assert!(result.is_ok());
        let messages = result.unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].message_type, "user");
        assert_eq!(messages[1].message_type, "assistant");
    }

    #[tokio::test]
    async fn test_load_session_messages_excludes_summary() {
        let temp_dir = TempDir::new().unwrap();

        let content = format!(
            "{}\n{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello"),
            create_sample_assistant_message("uuid-2", "session-1", "Hi!"),
            create_sample_summary_message("Test conversation summary")
        );

        let file_path = create_test_jsonl_file(&temp_dir, "test.jsonl", &content);

        let result = load_session_messages(file_path.to_string_lossy().to_string()).await;

        assert!(result.is_ok());
        let messages = result.unwrap();
        // Summary messages should be excluded
        assert_eq!(messages.len(), 2);

        // Verify no summary message is present
        let summary_msg = messages.iter().find(|m| m.message_type == "summary");
        assert!(summary_msg.is_none());
    }

    #[tokio::test]
    async fn test_load_session_messages_empty_file() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = create_test_jsonl_file(&temp_dir, "empty.jsonl", "");

        let result = load_session_messages(file_path.to_string_lossy().to_string()).await;

        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_load_session_messages_with_empty_lines() {
        let temp_dir = TempDir::new().unwrap();

        let content = format!(
            "\n{}\n\n{}\n\n",
            create_sample_user_message("uuid-1", "session-1", "Hello"),
            create_sample_assistant_message("uuid-2", "session-1", "Hi!")
        );

        let file_path = create_test_jsonl_file(&temp_dir, "test.jsonl", &content);

        let result = load_session_messages(file_path.to_string_lossy().to_string()).await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn test_load_session_messages_file_not_found() {
        let result = load_session_messages("/nonexistent/path/file.jsonl".to_string()).await;

        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Failed to open session file"));
    }

    #[tokio::test]
    async fn test_load_session_messages_with_malformed_json() {
        let temp_dir = TempDir::new().unwrap();

        // First line is valid, second is malformed
        let content = format!(
            "{}\n{{invalid json}}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello"),
            create_sample_assistant_message("uuid-2", "session-1", "Hi!")
        );

        let file_path = create_test_jsonl_file(&temp_dir, "test.jsonl", &content);

        let result = load_session_messages(file_path.to_string_lossy().to_string()).await;

        // Should still succeed with valid messages
        assert!(result.is_ok());
        let messages = result.unwrap();
        assert_eq!(messages.len(), 2);
    }

    #[tokio::test]
    async fn test_load_session_messages_paginated_basic() {
        let temp_dir = TempDir::new().unwrap();

        // Create 5 messages
        let mut content = String::new();
        for i in 1..=5 {
            content.push_str(&format!(
                "{}\n",
                create_sample_user_message(
                    &format!("uuid-{i}"),
                    "session-1",
                    &format!("Message {i}")
                )
            ));
        }

        let file_path = create_test_jsonl_file(&temp_dir, "test.jsonl", &content);

        let result =
            load_session_messages_paginated(file_path.to_string_lossy().to_string(), 0, 3, None)
                .await;

        assert!(result.is_ok());
        let page = result.unwrap();
        assert_eq!(page.total_count, 5);
        assert_eq!(page.messages.len(), 3);
        assert!(page.has_more);
    }

    /// An undated record the viewer still shows (`mode` carries no `timestamp`).
    /// Not `api-request-blob`: #768 excludes the request records from the viewer.
    fn create_sample_undated_record(session_id: &str) -> String {
        format!(r#"{{"type":"mode","sessionId":"{session_id}","mode":"normal"}}"#)
    }

    #[tokio::test]
    async fn test_undated_message_inherits_previous_timestamp() {
        let temp_dir = TempDir::new().unwrap();
        let content = format!(
            "{}\n{}\n{}\n",
            create_sample_user_message_at("u1", "s1", "2025-06-26T10:00:00Z", "first"),
            create_sample_undated_record("s1"),
            create_sample_user_message_at("u2", "s1", "2025-06-26T11:00:00Z", "second"),
        );
        let file_path = create_test_jsonl_file(&temp_dir, "test.jsonl", &content);

        let messages = load_session_messages(file_path.to_string_lossy().to_string())
            .await
            .unwrap();

        let timestamps: Vec<&str> = messages.iter().map(|m| m.timestamp.as_str()).collect();
        assert_eq!(
            timestamps,
            [
                "2025-06-26T10:00:00Z",
                "2025-06-26T10:00:00Z",
                "2025-06-26T11:00:00Z"
            ]
        );
    }

    #[tokio::test]
    async fn test_leading_undated_message_takes_next_timestamp() {
        let temp_dir = TempDir::new().unwrap();
        let content = format!(
            "{}\n{}\n",
            create_sample_undated_record("s1"),
            create_sample_user_message_at("u1", "s1", "2025-06-26T10:00:00Z", "first"),
        );
        let file_path = create_test_jsonl_file(&temp_dir, "test.jsonl", &content);

        let messages = load_session_messages(file_path.to_string_lossy().to_string())
            .await
            .unwrap();

        assert_eq!(messages[0].timestamp, "2025-06-26T10:00:00Z");
    }

    #[tokio::test]
    async fn test_paginated_undated_message_looks_before_its_page() {
        let temp_dir = TempDir::new().unwrap();
        let content = format!(
            "{}\n{}\n{}\n",
            create_sample_user_message_at("u1", "s1", "2025-06-26T10:00:00Z", "first"),
            create_sample_undated_record("s1"),
            create_sample_user_message_at("u2", "s1", "2025-06-26T11:00:00Z", "second"),
        );
        let file_path = create_test_jsonl_file(&temp_dir, "test.jsonl", &content);

        // offset counts from the end: skip "second", take only the blob.
        let page =
            load_session_messages_paginated(file_path.to_string_lossy().to_string(), 1, 1, None)
                .await
                .unwrap();

        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.messages[0].message_type, "mode");
        assert_eq!(page.messages[0].timestamp, "2025-06-26T10:00:00Z");
    }

    #[tokio::test]
    async fn test_load_session_messages_paginated_merges_continuation_chain() {
        let temp_dir = TempDir::new().unwrap();
        let older_content = format!(
            "{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Before"),
            create_sample_assistant_message("tail-uuid", "session-1", "Earlier reply")
        );
        create_test_jsonl_file(&temp_dir, "older.jsonl", &older_content);

        let newer_content = format!(
            "{{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary-1\",\"logicalParentUuid\":\"tail-uuid\",\"sessionId\":\"session-2\",\"timestamp\":\"2025-06-26T10:02:00Z\"}}\n{}\n{}\n",
            create_sample_user_message("uuid-3", "session-2", "After"),
            create_sample_assistant_message("uuid-4", "session-2", "Latest reply")
        );
        let newer_path = create_test_jsonl_file(&temp_dir, "newer.jsonl", &newer_content);
        let newer_path_string = newer_path.to_string_lossy().to_string();

        let all_messages = load_session_messages(newer_path_string.clone())
            .await
            .unwrap();
        assert_eq!(
            all_messages
                .iter()
                .map(|message| message.uuid.as_str())
                .collect::<Vec<_>>(),
            vec!["uuid-1", "tail-uuid", "boundary-1", "uuid-3", "uuid-4"]
        );
        assert_eq!(
            get_session_message_count(newer_path_string.clone(), None)
                .await
                .unwrap(),
            5
        );

        let first_page = load_session_messages_paginated(newer_path_string, 0, 3, None)
            .await
            .unwrap();
        assert_eq!(first_page.total_count, 5);
        assert_eq!(first_page.messages.len(), 3);
        assert_eq!(first_page.messages[0].uuid, "boundary-1");
        assert!(first_page.has_more);
    }

    #[tokio::test]
    async fn test_load_session_messages_paginated_offset() {
        let temp_dir = TempDir::new().unwrap();

        let mut content = String::new();
        for i in 1..=5 {
            content.push_str(&format!(
                "{}\n",
                create_sample_user_message(
                    &format!("uuid-{i}"),
                    "session-1",
                    &format!("Message {i}")
                )
            ));
        }

        let file_path = create_test_jsonl_file(&temp_dir, "test.jsonl", &content);

        // Get second page
        let result =
            load_session_messages_paginated(file_path.to_string_lossy().to_string(), 3, 3, None)
                .await;

        assert!(result.is_ok());
        let page = result.unwrap();
        assert_eq!(page.total_count, 5);
        assert_eq!(page.messages.len(), 2); // Only 2 remaining
        assert!(!page.has_more);
    }

    /// Lines that pass the fast classifier (type plus a present `sessionId` or
    /// `timestamp`) but fail the full `RawLogEntry` parse: a numeric
    /// `sessionId`, a numeric `timestamp`, and a numeric `cwd`.
    fn create_unparseable_classified_lines(tag: &str) -> String {
        [
            format!(
                r#"{{"uuid":"{tag}-bad-sid","sessionId":42,"timestamp":"2025-06-26T10:00:00Z","type":"user","message":{{"role":"user","content":"x"}}}}"#
            ),
            format!(
                r#"{{"uuid":"{tag}-bad-ts","sessionId":"s","timestamp":1750932000,"type":"user","message":{{"role":"user","content":"x"}}}}"#
            ),
            format!(
                r#"{{"uuid":"{tag}-bad-cwd","sessionId":"s","timestamp":"2025-06-26T10:00:00Z","type":"user","cwd":7,"message":{{"role":"user","content":"x"}}}}"#
            ),
        ]
        .join("\n")
    }

    /// Walk every page from the newest end, as the frontend does, and return
    /// the loaded uuids oldest-to-newest plus the pages seen. Panics if paging
    /// does not terminate.
    async fn walk_all_pages(path: &str, limit: usize) -> (Vec<String>, Vec<MessagePage>) {
        let mut offset = 0;
        let mut pages = Vec::new();
        let mut uuids: Vec<String> = Vec::new();
        for _ in 0..50 {
            let page = load_session_messages_paginated(path.to_string(), offset, limit, None)
                .await
                .unwrap();
            assert!(
                page.next_offset > offset || !page.has_more,
                "page at offset {offset} did not advance: {page:?}"
            );
            let mut older: Vec<String> = page.messages.iter().map(|m| m.uuid.clone()).collect();
            older.extend(uuids);
            uuids = older;
            offset = page.next_offset;
            let done = !page.has_more;
            pages.push(page);
            if done {
                return (uuids, pages);
            }
        }
        panic!("pagination did not terminate");
    }

    #[tokio::test]
    async fn test_paginated_advances_past_unparseable_classified_lines() {
        let temp_dir = TempDir::new().unwrap();
        // Oldest valid message, then a full page of lines that classify but
        // do not parse, then two newer valid messages.
        let content = format!(
            "{}\n{}\n{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Oldest"),
            create_unparseable_classified_lines("a"),
            create_sample_user_message("uuid-2", "session-1", "Middle"),
            create_sample_assistant_message("uuid-3", "session-1", "Newest"),
        );
        let path = create_test_jsonl_file(&temp_dir, "test.jsonl", &content);
        let path = path.to_string_lossy().to_string();

        let (uuids, pages) = walk_all_pages(&path, 2).await;
        assert_eq!(uuids, vec!["uuid-1", "uuid-2", "uuid-3"]);

        // total_count counts classified lines; next_offset advances by the
        // lines consumed, including ones that produced no message.
        let offsets: Vec<(usize, usize, bool, usize)> = pages
            .iter()
            .map(|p| (p.messages.len(), p.next_offset, p.has_more, p.total_count))
            .collect();
        assert_eq!(
            offsets,
            vec![(2, 2, true, 6), (0, 4, true, 6), (1, 6, false, 6)]
        );
    }

    #[tokio::test]
    async fn test_paginated_chain_advances_past_unparseable_classified_lines() {
        let temp_dir = TempDir::new().unwrap();
        let older_content = format!(
            "{}\n{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Before"),
            create_unparseable_classified_lines("old"),
            create_sample_assistant_message("tail-uuid", "session-1", "Earlier reply")
        );
        create_test_jsonl_file(&temp_dir, "older.jsonl", &older_content);

        let newer_content = format!(
            "{{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary-1\",\"logicalParentUuid\":\"tail-uuid\",\"sessionId\":\"session-2\",\"timestamp\":\"2025-06-26T10:02:00Z\"}}\n{}\n{}\n{}\n",
            create_unparseable_classified_lines("new"),
            create_sample_user_message("uuid-3", "session-2", "After"),
            create_sample_assistant_message("uuid-4", "session-2", "Latest reply")
        );
        let newer_path = create_test_jsonl_file(&temp_dir, "newer.jsonl", &newer_content);
        let newer_path = newer_path.to_string_lossy().to_string();

        for limit in 1..=4 {
            let (uuids, pages) = walk_all_pages(&newer_path, limit).await;
            assert_eq!(
                uuids,
                vec!["uuid-1", "tail-uuid", "boundary-1", "uuid-3", "uuid-4"],
                "limit {limit}"
            );
            let last = pages.last().unwrap();
            assert_eq!(last.total_count, 11, "limit {limit}");
            assert_eq!(last.next_offset, 11, "limit {limit}");
        }
    }

    #[tokio::test]
    async fn test_load_session_messages_paginated_exclude_sidechain() {
        let temp_dir = TempDir::new().unwrap();

        let content = r#"{"uuid":"uuid-1","sessionId":"session-1","timestamp":"2025-06-26T10:00:00Z","type":"user","message":{"role":"user","content":"Hello"},"isSidechain":false}
{"uuid":"uuid-2","sessionId":"session-1","timestamp":"2025-06-26T10:01:00Z","type":"user","message":{"role":"user","content":"Sidechain"},"isSidechain":true}
{"uuid":"uuid-3","sessionId":"session-1","timestamp":"2025-06-26T10:02:00Z","type":"user","message":{"role":"user","content":"World"},"isSidechain":false}
"#;

        let file_path = create_test_jsonl_file(&temp_dir, "test.jsonl", content);

        // With exclude_sidechain = true
        let result = load_session_messages_paginated(
            file_path.to_string_lossy().to_string(),
            0,
            10,
            Some(true),
        )
        .await;

        assert!(result.is_ok());
        let page = result.unwrap();
        assert_eq!(page.total_count, 2); // Sidechain message excluded
    }

    #[tokio::test]
    async fn test_get_session_message_count() {
        let temp_dir = TempDir::new().unwrap();

        let mut content = String::new();
        for i in 1..=10 {
            content.push_str(&format!(
                "{}\n",
                create_sample_user_message(
                    &format!("uuid-{i}"),
                    "session-1",
                    &format!("Message {i}")
                )
            ));
        }
        // Add a summary (should not be counted)
        content.push_str(&format!("{}\n", create_sample_summary_message("Summary")));

        let file_path = create_test_jsonl_file(&temp_dir, "test.jsonl", &content);

        let result = get_session_message_count(file_path.to_string_lossy().to_string(), None).await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 10); // Summary not counted
    }

    #[tokio::test]
    async fn test_get_session_message_count_exclude_sidechain() {
        let temp_dir = TempDir::new().unwrap();

        let content = r#"{"uuid":"uuid-1","sessionId":"session-1","timestamp":"2025-06-26T10:00:00Z","type":"user","message":{"role":"user","content":"Hello"},"isSidechain":false}
{"uuid":"uuid-2","sessionId":"session-1","timestamp":"2025-06-26T10:01:00Z","type":"user","message":{"role":"user","content":"Sidechain"},"isSidechain":true}
{"uuid":"uuid-3","sessionId":"session-1","timestamp":"2025-06-26T10:02:00Z","type":"user","message":{"role":"user","content":"World"}}
"#;

        let file_path = create_test_jsonl_file(&temp_dir, "test.jsonl", content);

        // Without exclude
        let count_all = get_session_message_count(file_path.to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(count_all, 3);

        // With exclude
        let count_filtered =
            get_session_message_count(file_path.to_string_lossy().to_string(), Some(true))
                .await
                .unwrap();
        assert_eq!(count_filtered, 2);
    }

    #[tokio::test]
    async fn test_get_session_message_offset_basic() {
        let temp_dir = TempDir::new().unwrap();

        let mut content = String::new();
        for i in 1..=5 {
            content.push_str(&format!(
                "{}\n",
                create_sample_user_message(
                    &format!("uuid-{i}"),
                    "session-1",
                    &format!("Message {i}")
                )
            ));
        }
        let file_path = create_test_jsonl_file(&temp_dir, "test.jsonl", &content);
        let path = file_path.to_string_lossy().to_string();

        // Newest message → offset 0
        let newest = get_session_message_offset(path.clone(), "uuid-5".to_string(), None).unwrap();
        assert_eq!(newest, Some(0));

        // Oldest message → offset 4 (4 visible messages are newer)
        let oldest = get_session_message_offset(path.clone(), "uuid-1".to_string(), None).unwrap();
        assert_eq!(oldest, Some(4));

        // Loading offset=0, limit=offset+1 must include the target uuid.
        let needed = oldest.unwrap() + 1;
        let page = load_session_messages_paginated(path.clone(), 0, needed, None)
            .await
            .unwrap();
        assert!(page.messages.iter().any(|m| m.uuid == "uuid-1"));

        // Unknown uuid → None
        let missing = get_session_message_offset(path, "no-such-uuid".to_string(), None).unwrap();
        assert_eq!(missing, None);
    }

    #[tokio::test]
    async fn test_get_session_message_offset_skips_invisible_lines() {
        let temp_dir = TempDir::new().unwrap();

        // sidechain + summary lines must not shift the offset when excluded
        let content = r#"{"uuid":"uuid-1","sessionId":"session-1","timestamp":"2025-06-26T10:00:00Z","type":"user","message":{"role":"user","content":"Hello"},"isSidechain":false}
{"uuid":"uuid-2","sessionId":"session-1","timestamp":"2025-06-26T10:01:00Z","type":"user","message":{"role":"user","content":"Sidechain"},"isSidechain":true}
{"type":"summary","summary":"A summary","leafUuid":"uuid-3"}
{"uuid":"uuid-4","sessionId":"session-1","timestamp":"2025-06-26T10:02:00Z","type":"user","message":{"role":"user","content":"World"},"isSidechain":false}
"#;
        let file_path = create_test_jsonl_file(&temp_dir, "test.jsonl", content);
        let path = file_path.to_string_lossy().to_string();

        // With sidechain excluded: visible = [uuid-1, uuid-4]
        let offset =
            get_session_message_offset(path.clone(), "uuid-1".to_string(), Some(true)).unwrap();
        assert_eq!(offset, Some(1));

        // Without exclusion: visible = [uuid-1, uuid-2, uuid-4]
        let offset_all =
            get_session_message_offset(path.clone(), "uuid-1".to_string(), None).unwrap();
        assert_eq!(offset_all, Some(2));

        // Sidechain uuid itself is findable when not excluded
        let sidechain = get_session_message_offset(path, "uuid-2".to_string(), None).unwrap();
        assert_eq!(sidechain, Some(1));
    }

    #[tokio::test]
    async fn test_load_project_sessions_basic() {
        let temp_dir = TempDir::new().unwrap();

        let content = format!(
            "{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello from test"),
            create_sample_assistant_message("uuid-2", "session-1", "Hi!")
        );

        let file_path = temp_dir.path().join("test.jsonl");
        let mut file = File::create(&file_path).unwrap();
        file.write_all(content.as_bytes()).unwrap();

        let result =
            load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None).await;

        assert!(result.is_ok());
        let sessions = result.unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].message_count, 2);
    }

    #[tokio::test]
    async fn test_load_project_sessions_prefers_jsonl_cwd_for_project_name() {
        let temp_dir = TempDir::new().unwrap();
        let project_dir = temp_dir.path().join("-home-cym-claude-prompt-design");
        std::fs::create_dir_all(&project_dir).unwrap();
        let actual_cwd = temp_dir.path().join("claude_prompt_design");
        std::fs::create_dir_all(&actual_cwd).unwrap();
        // Built with `json!` rather than interpolated into a raw string: on
        // Windows the cwd contains backslashes, which have to be JSON-escaped.
        // Unescaped they made the line unparseable, so the loader returned no
        // sessions at all and the assertion failed on the count (#541).
        let content = format!(
            "{}\n",
            serde_json::json!({
                "uuid": "uuid-1",
                "sessionId": "session-1",
                "timestamp": "2025-06-26T10:00:00Z",
                "type": "user",
                "cwd": actual_cwd.to_string_lossy(),
                "message": { "role": "user", "content": "Hello world" },
            })
        );
        let file_path = project_dir.join("test.jsonl");
        let mut file = File::create(&file_path).unwrap();
        file.write_all(content.as_bytes()).unwrap();

        let result = load_project_sessions(project_dir.to_string_lossy().to_string(), None)
            .await
            .unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].project_name, "claude_prompt_design");
    }

    #[tokio::test]
    async fn test_load_project_sessions_prefers_verified_folder_over_stale_cwd() {
        let temp_dir = TempDir::new().unwrap();
        // The folder name must decode to a directory that really exists. This
        // borrowed `/usr/lib`, which Windows does not have (#541); it is built
        // now. The `.claude/projects/` marker still has to be present for
        // verified decoding to engage.
        let (encoded, real_root) =
            crate::test_utils::make_encoded_path("cchv_541_load_stale", &["lib"]);
        let project_dir = temp_dir
            .path()
            .join(".claude")
            .join("projects")
            .join(&encoded);
        std::fs::create_dir_all(&project_dir).unwrap();

        // Stale embedded cwd simulates a session moved into this folder by hand.
        let content = format!(
            "{}\n",
            serde_json::json!({
                "uuid": "uuid-1",
                "sessionId": "session-1",
                "timestamp": "2025-06-26T10:00:00Z",
                "type": "user",
                "cwd": crate::test_utils::abs("some/stale/Dev"),
                "message": { "role": "user", "content": "Hello world" },
            })
        );
        let file_path = project_dir.join("test.jsonl");
        let mut file = File::create(&file_path).unwrap();
        file.write_all(content.as_bytes()).unwrap();

        let result = load_project_sessions(project_dir.to_string_lossy().to_string(), None)
            .await
            .unwrap();
        std::fs::remove_dir_all(&real_root).ok();

        assert_eq!(result.len(), 1);
        // Verified folder name wins over the stale cwd.
        assert_eq!(result[0].project_name, "lib");
    }

    #[tokio::test]
    async fn test_load_project_sessions_with_summary() {
        let temp_dir = TempDir::new().unwrap();

        let content = format!(
            "{}\n{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello"),
            create_sample_assistant_message("uuid-2", "session-1", "Hi!"),
            create_sample_summary_message("This is the session summary")
        );

        let file_path = temp_dir.path().join("test.jsonl");
        let mut file = File::create(&file_path).unwrap();
        file.write_all(content.as_bytes()).unwrap();

        let result =
            load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None).await;

        assert!(result.is_ok());
        let sessions = result.unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].summary,
            Some("This is the session summary".to_string())
        );
    }

    #[tokio::test]
    async fn test_load_project_sessions_multiple_files() {
        let temp_dir = TempDir::new().unwrap();

        // Create first session file
        let content1 = format!(
            "{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello")
        );
        let file_path1 = temp_dir.path().join("session1.jsonl");
        let mut file1 = File::create(&file_path1).unwrap();
        file1.write_all(content1.as_bytes()).unwrap();

        // Create second session file
        let content2 = format!(
            "{}\n{}\n",
            create_sample_user_message("uuid-2", "session-2", "World"),
            create_sample_assistant_message("uuid-3", "session-2", "!")
        );
        let file_path2 = temp_dir.path().join("session2.jsonl");
        let mut file2 = File::create(&file_path2).unwrap();
        file2.write_all(content2.as_bytes()).unwrap();

        let result =
            load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None).await;

        assert!(result.is_ok());
        let sessions = result.unwrap();
        assert_eq!(sessions.len(), 2);
    }

    #[tokio::test]
    async fn page_offsets_survive_cache_warming_when_logs_have_been_copied() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().to_string_lossy().into_owned();
        let copied = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        for i in 0..300 {
            let id = format!("session-{i:03}");
            let path = create_test_jsonl_file(
                &dir,
                &format!("{id}.jsonl"),
                &create_sample_user_message("uuid", &id, "copied session"),
            );
            // All files are newer than their messages. Ties must also be stable.
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(copied + std::time::Duration::from_secs(i / 3))
                .unwrap();
        }
        for _ in 0..2 {
            let mut ids = std::collections::HashSet::new();
            let mut offset = 0;
            loop {
                let page = load_project_sessions_page(
                    project.clone(),
                    Some(true),
                    Some(offset),
                    Some(250),
                )
                .await
                .unwrap();
                assert_eq!(page.total, 300);
                assert!(page.next_offset > offset);
                for session in page.sessions {
                    assert!(ids.insert(session.session_id), "repeated a previous page");
                }
                if !page.has_more {
                    break;
                }
                offset = page.next_offset;
            }
            assert_eq!(ids.len(), 300);
        }
    }

    #[tokio::test]
    async fn full_scan_between_pages_does_not_move_unseen_files_ahead_of_the_cursor() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().to_string_lossy().into_owned();
        // Old mtimes in the reverse of the message order. An unrelated full
        // scan should neither skip b,c nor change the order of this walk.
        for (i, id) in ["a", "b", "c"].into_iter().enumerate() {
            let path = create_test_jsonl_file(
                &dir,
                &format!("{id}.jsonl"),
                &create_sample_user_message_at(
                    id,
                    id,
                    &format!("2026-01-01T00:0{i}:00Z"),
                    "message",
                ),
            );
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(
                    SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(100 - i as u64),
                )
                .unwrap();
        }
        let first = load_project_sessions_page(project.clone(), None, None, Some(1))
            .await
            .unwrap();
        assert_eq!(first.sessions[0].actual_session_id, "a");
        let all = load_project_sessions(project.clone(), None).await.unwrap();
        assert_eq!(all[0].actual_session_id, "c");
        let rest =
            load_project_sessions_page(project.clone(), None, Some(first.next_offset), Some(2))
                .await
                .unwrap();
        assert_eq!(
            rest.sessions
                .iter()
                .map(|s| s.actual_session_id.as_str())
                .collect::<Vec<_>>(),
            ["c", "b"]
        );
        let warm = load_project_sessions_page(project.clone(), None, None, Some(1))
            .await
            .unwrap();
        assert_eq!(warm.sessions[0].actual_session_id, "c");
        fs::remove_file(dir.path().join("c.jsonl")).unwrap();
        let full = load_project_sessions(project.clone(), None).await.unwrap();
        assert_eq!(full.len(), 2);
        assert_eq!(load_cache(&project).entries.len(), 2);
    }

    #[tokio::test]
    async fn in_place_rewrite_followed_by_growth_rechecks_the_old_record() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().to_string_lossy().into_owned();
        let old = create_sample_user_message("a", "s", "before");
        let path = create_test_jsonl_file(&dir, "s.jsonl", &format!("{old}\n"));
        assert_eq!(
            load_project_sessions(project.clone(), None).await.unwrap()[0]
                .summary
                .as_deref(),
            Some("before")
        );
        let replaced = old.replace("before", "edited");
        let added = create_sample_user_message("b", "s", "later");
        fs::write(path, format!("{replaced}\n{added}\n")).unwrap();
        let refreshed = load_project_sessions(project, None).await.unwrap();
        assert_eq!(refreshed[0].summary.as_deref(), Some("edited"));
        assert_eq!(refreshed[0].message_count, 2);
    }

    #[tokio::test]
    async fn metadata_refresh_rechecks_same_size_replacement_within_a_second() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().to_string_lossy().into_owned();
        let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let path = dir.path().join("session.jsonl");
        for (text, nanos) in [("original text", 0), ("replaced text", 400_000_000)] {
            if path.exists() {
                fs::remove_file(&path).unwrap();
            }
            let mut file = File::create(&path).unwrap();
            writeln!(
                file,
                "{}",
                create_sample_user_message("one", "session", text)
            )
            .unwrap();
            file.set_modified(time + std::time::Duration::from_nanos(nanos))
                .unwrap();
            drop(file);
            let page = load_project_sessions_page(project.clone(), None, None, None)
                .await
                .unwrap();
            assert_eq!(page.sessions[0].summary.as_deref(), Some(text));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_read_error_does_not_cache_an_empty_session_after_access_is_restored() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let project = dir.path().to_string_lossy().into_owned();
        let line = create_sample_user_message("one", "session", "retry");
        let path = create_test_jsonl_file(&dir, "session.jsonl", &format!("{line}\n"));
        let before = FileVersion::at(&path).unwrap();
        let original = path.metadata().unwrap().permissions();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        // A privileged runner can still read a mode-000 file.
        if File::open(&path).is_err() {
            let page = load_project_sessions_page(project.clone(), None, None, None)
                .await
                .unwrap();
            assert_eq!(page.sessions.len(), 0);
            assert!(!load_cache(&project)
                .entries
                .contains_key(path.to_string_lossy().as_ref()));
        }
        fs::set_permissions(&path, original).unwrap();
        // chmod updates Unix ctime. Identity, length and content mtime
        // are unchanged, and the failed read must not have seeded a row.
        let after = FileVersion::at(&path).unwrap();
        assert_eq!(after.id, before.id);
        assert_eq!(after.len, before.len);
        assert_eq!(after.modified, before.modified);
        let page = load_project_sessions_page(project, None, None, None)
            .await
            .unwrap();
        assert_eq!(page.sessions.len(), 1);
        assert_eq!(page.sessions[0].message_count, 1);
    }

    #[tokio::test]
    async fn metadata_refresh_retries_an_incomplete_last_line() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().to_string_lossy().into_owned();
        let first = create_sample_user_message("one", "session", "first message");
        let last = create_sample_user_message("two", "session", "second message");
        let path =
            create_test_jsonl_file(&dir, "session.jsonl", &format!("{first}\n{}", &last[..36]));
        assert_eq!(
            load_project_sessions(project.clone(), None).await.unwrap()[0].message_count,
            1
        );
        let mut file = File::options().append(true).open(path).unwrap();
        writeln!(file, "{}", &last[36..]).unwrap();
        drop(file);
        assert_eq!(
            load_project_sessions(project.clone(), None).await.unwrap()[0].message_count,
            2
        );
        let page = load_project_sessions_page(project, None, None, None)
            .await
            .unwrap();
        assert_eq!(page.sessions[0].message_count, 2);
    }

    #[tokio::test]
    async fn test_load_project_sessions_page_uses_cache_and_offsets() {
        let temp_dir = TempDir::new().unwrap();

        let sessions = [
            (
                "old.jsonl",
                "session-old",
                "2025-06-26T09:00:00Z",
                "Old session",
            ),
            (
                "new.jsonl",
                "session-new",
                "2025-06-26T11:00:00Z",
                "New session",
            ),
            (
                "mid.jsonl",
                "session-mid",
                "2025-06-26T10:00:00Z",
                "Middle session",
            ),
        ];

        for (filename, session_id, timestamp, content) in sessions {
            let file_path = temp_dir.path().join(filename);
            let mut file = File::create(&file_path).unwrap();
            let line = create_sample_user_message_at(
                &format!("uuid-{session_id}"),
                session_id,
                timestamp,
                content,
            );
            file.write_all(format!("{line}\n").as_bytes()).unwrap();
        }

        let project_path = temp_dir.path().to_string_lossy().to_string();
        let full = load_project_sessions(project_path.clone(), None)
            .await
            .unwrap();
        assert_eq!(full.len(), 3);

        let first_page = load_project_sessions_page(project_path.clone(), None, Some(0), Some(2))
            .await
            .unwrap();

        assert_eq!(first_page.total, 3);
        assert_eq!(first_page.sessions.len(), 2);
        assert_eq!(first_page.offset, 0);
        assert_eq!(first_page.next_offset, 2);
        assert!(first_page.has_more);
        assert_eq!(first_page.sessions[0].actual_session_id, "session-new");
        assert_eq!(first_page.sessions[1].actual_session_id, "session-mid");

        let second_page =
            load_project_sessions_page(project_path, None, Some(first_page.next_offset), Some(2))
                .await
                .unwrap();

        assert_eq!(second_page.total, 3);
        assert_eq!(second_page.sessions.len(), 1);
        assert_eq!(second_page.offset, 2);
        assert_eq!(second_page.next_offset, 3);
        assert!(!second_page.has_more);
        assert_eq!(second_page.sessions[0].actual_session_id, "session-old");
    }

    #[tokio::test]
    async fn test_load_project_sessions_page_rejects_invalid_project_path() {
        let empty = load_project_sessions_page("  ".to_string(), None, None, None).await;
        assert_eq!(empty.err().unwrap(), "project_path is required");

        let relative =
            load_project_sessions_page("relative/project".to_string(), None, None, None).await;
        assert_eq!(
            relative.err().unwrap(),
            "project_path must be an absolute path"
        );
    }

    #[tokio::test]
    async fn test_load_project_sessions_page_skips_invalid_candidates() {
        let temp_dir = TempDir::new().unwrap();

        let valid_1 = create_test_jsonl_file(
            &temp_dir,
            "valid-1.jsonl",
            &format!(
                "{}\n",
                create_sample_user_message("uuid-valid-1", "session-valid-1", "Hello")
            ),
        );
        let invalid = create_test_jsonl_file(&temp_dir, "invalid.jsonl", "{}\n");
        let valid_2 = create_test_jsonl_file(
            &temp_dir,
            "valid-2.jsonl",
            &format!(
                "{}\n",
                create_sample_user_message("uuid-valid-2", "session-valid-2", "World")
            ),
        );

        // Pin distinct mtimes so the recency-sorted candidate order is
        // deterministic and the invalid file falls inside the first page's
        // scan window (valid-1 newest, invalid middle, valid-2 oldest).
        let base = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_750_000_000);
        for (path, age_secs) in [(&valid_1, 0u64), (&invalid, 60), (&valid_2, 120)] {
            let file = File::options().write(true).open(path).unwrap();
            file.set_modified(base - std::time::Duration::from_secs(age_secs))
                .unwrap();
        }

        let project_path = temp_dir.path().to_string_lossy().to_string();
        let page = load_project_sessions_page(project_path.clone(), None, Some(0), Some(2))
            .await
            .unwrap();

        let session_ids: Vec<&str> = page
            .sessions
            .iter()
            .map(|session| session.actual_session_id.as_str())
            .collect();
        assert_eq!(page.total, 2);
        assert_eq!(page.sessions.len(), 2);
        assert_eq!(page.next_offset, 3);
        assert!(!page.has_more);
        assert!(session_ids.contains(&"session-valid-1"));
        assert!(session_ids.contains(&"session-valid-2"));

        let second_page =
            load_project_sessions_page(project_path, None, Some(page.next_offset), Some(2))
                .await
                .unwrap();
        assert_eq!(second_page.total, 2);
        assert!(second_page.sessions.is_empty());
        assert!(!second_page.has_more);
    }

    #[tokio::test]
    async fn test_load_project_sessions_page_total_stays_cumulative_without_disk_cache() {
        let temp_dir = TempDir::new().unwrap();

        let valid_1 = create_test_jsonl_file(
            &temp_dir,
            "valid-1.jsonl",
            &format!(
                "{}\n",
                create_sample_user_message("uuid-valid-1", "session-valid-1", "Hello")
            ),
        );
        let invalid = create_test_jsonl_file(&temp_dir, "invalid.jsonl", "{}\n");
        let valid_2 = create_test_jsonl_file(
            &temp_dir,
            "valid-2.jsonl",
            &format!(
                "{}\n",
                create_sample_user_message("uuid-valid-2", "session-valid-2", "World")
            ),
        );

        let base = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_750_000_000);
        for (path, age_secs) in [(&valid_1, 0u64), (&invalid, 60), (&valid_2, 120)] {
            let file = File::options().write(true).open(path).unwrap();
            file.set_modified(base - std::time::Duration::from_secs(age_secs))
                .unwrap();
        }

        let project_path = temp_dir.path().to_string_lossy().to_string();
        let first_page = load_project_sessions_page(project_path.clone(), None, Some(0), Some(2))
            .await
            .unwrap();
        assert_eq!(first_page.total, 2);
        assert_eq!(first_page.sessions.len(), 2);

        // Simulate the best-effort cache write being lost (e.g. full disk or
        // read-only project dir): later pages must still account for the
        // candidates already dropped by earlier pages via the in-memory
        // registry, so `total` stays consistent on every page.
        std::fs::remove_file(temp_dir.path().join(".session_cache.json")).unwrap();

        let second_page =
            load_project_sessions_page(project_path, None, Some(first_page.next_offset), Some(2))
                .await
                .unwrap();
        assert_eq!(second_page.total, 2);
        assert!(second_page.sessions.is_empty());
        assert!(!second_page.has_more);
    }

    #[test]
    fn test_find_project_session_by_path_returns_the_session() {
        let temp_dir = TempDir::new().unwrap();
        create_test_jsonl_file(
            &temp_dir,
            "other.jsonl",
            &format!(
                "{}\n",
                create_sample_user_message("uuid-o", "session-other", "Other")
            ),
        );
        let target = create_test_jsonl_file(
            &temp_dir,
            "target.jsonl",
            &format!(
                "{}\n",
                create_sample_user_message("uuid-t", "session-target", "Hi")
            ),
        );

        let session = find_project_session_by_path(
            &temp_dir.path().to_string_lossy(),
            &target.to_string_lossy(),
            None,
        )
        .unwrap()
        .expect("session should be found");

        assert_eq!(session.actual_session_id, "session-target");
        assert_eq!(session.file_path, target.to_string_lossy());
        assert_eq!(session.message_count, 1);
    }

    #[test]
    fn test_find_project_session_by_path_reports_a_deleted_file_as_none() {
        let temp_dir = TempDir::new().unwrap();
        let gone = temp_dir.path().join("gone.jsonl");

        let result = find_project_session_by_path(
            &temp_dir.path().to_string_lossy(),
            &gone.to_string_lossy(),
            None,
        );

        assert!(
            matches!(result, Ok(None)),
            "expected Ok(None), got {result:?}"
        );
    }

    #[test]
    fn test_find_project_session_by_path_rejects_paths_outside_the_project() {
        let temp_dir = TempDir::new().unwrap();
        let outside_dir = TempDir::new().unwrap();
        let outside = create_test_jsonl_file(
            &outside_dir,
            "outside.jsonl",
            &format!(
                "{}\n",
                create_sample_user_message("uuid-x", "session-x", "X")
            ),
        );
        let project = temp_dir.path().to_string_lossy().to_string();

        assert!(find_project_session_by_path(&project, &outside.to_string_lossy(), None).is_err());
        assert!(find_project_session_by_path(&project, "relative/a.jsonl", None).is_err());
        assert!(
            find_project_session_by_path("relative", &outside.to_string_lossy(), None).is_err()
        );
        let traversal = temp_dir.path().join("..").join(
            outside
                .strip_prefix(outside_dir.path().parent().unwrap())
                .unwrap(),
        );
        assert!(
            find_project_session_by_path(&project, &traversal.to_string_lossy(), None).is_err()
        );
    }

    #[test]
    fn test_find_project_session_by_path_gives_one_error_for_any_outside_path() {
        // Existing or missing, an outside path must get the same answer, so
        // the lookup can't be used to probe the filesystem.
        let temp_dir = TempDir::new().unwrap();
        let outside_dir = TempDir::new().unwrap();
        let existing = create_test_jsonl_file(
            &outside_dir,
            "outside.jsonl",
            &format!(
                "{}\n",
                create_sample_user_message("uuid-x", "session-x", "X")
            ),
        );
        let missing = outside_dir.path().join("missing.jsonl");
        let missing_dir = outside_dir.path().join("no-such-dir").join("a.jsonl");
        let project = temp_dir.path().to_string_lossy().to_string();

        for path in [&existing, &missing, &missing_dir] {
            assert_eq!(
                find_project_session_by_path(&project, &path.to_string_lossy(), None).unwrap_err(),
                "file_path is outside the project",
                "path: {}",
                path.display()
            );
        }
    }

    #[test]
    fn test_find_project_session_by_path_drops_a_session_the_sidechain_filter_empties() {
        // Matches the page loader, which drops sessions whose every message
        // is a sidechain when sidechains are excluded.
        let temp_dir = TempDir::new().unwrap();
        let file = create_test_jsonl_file(
            &temp_dir,
            "sidechain.jsonl",
            r#"{"uuid":"uuid-1","sessionId":"session-1","timestamp":"2025-06-26T10:00:00Z","type":"user","message":{"role":"user","content":"Side"},"isSidechain":true}
"#,
        );
        let project = temp_dir.path().to_string_lossy().to_string();
        let file = file.to_string_lossy().to_string();

        assert!(matches!(
            find_project_session_by_path(&project, &file, Some(true)),
            Ok(None)
        ));
        assert!(matches!(
            find_project_session_by_path(&project, &file, Some(false)),
            Ok(Some(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn test_find_project_session_by_path_symlink_outside_gets_the_outside_error() {
        let temp_dir = TempDir::new().unwrap();
        let outside_dir = TempDir::new().unwrap();
        let target = create_test_jsonl_file(
            &outside_dir,
            "target.jsonl",
            &format!(
                "{}\n",
                create_sample_user_message("uuid-x", "session-x", "X")
            ),
        );
        let link = outside_dir.path().join("link.jsonl");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert_eq!(
            find_project_session_by_path(
                &temp_dir.path().to_string_lossy(),
                &link.to_string_lossy(),
                None
            )
            .unwrap_err(),
            "file_path is outside the project"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_find_project_session_by_path_rejects_a_symlink_escape() {
        let temp_dir = TempDir::new().unwrap();
        let outside_dir = TempDir::new().unwrap();
        let outside = create_test_jsonl_file(
            &outside_dir,
            "outside.jsonl",
            &format!(
                "{}\n",
                create_sample_user_message("uuid-x", "session-x", "X")
            ),
        );
        let link = temp_dir.path().join("linked.jsonl");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let result = find_project_session_by_path(
            &temp_dir.path().to_string_lossy(),
            &link.to_string_lossy(),
            None,
        );

        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_load_project_sessions_page_ignores_symlinked_jsonl_outside_project() {
        let temp_dir = TempDir::new().unwrap();
        let outside_dir = TempDir::new().unwrap();
        let outside_file = create_test_jsonl_file(
            &outside_dir,
            "outside.jsonl",
            &format!(
                "{}\n",
                create_sample_user_message("uuid-outside", "session-outside", "Outside")
            ),
        );
        let link_path = temp_dir.path().join("linked-outside.jsonl");
        std::os::unix::fs::symlink(&outside_file, link_path).unwrap();

        let page = load_project_sessions_page(
            temp_dir.path().to_string_lossy().to_string(),
            None,
            Some(0),
            Some(2),
        )
        .await
        .unwrap();

        assert_eq!(page.total, 0);
        assert!(page.sessions.is_empty());
        assert!(!page.has_more);
    }

    #[tokio::test]
    async fn test_load_project_sessions_exclude_sidechain() {
        let temp_dir = TempDir::new().unwrap();

        let content = r#"{"uuid":"uuid-1","sessionId":"session-1","timestamp":"2025-06-26T10:00:00Z","type":"user","message":{"role":"user","content":"Hello"},"isSidechain":false}
{"uuid":"uuid-2","sessionId":"session-1","timestamp":"2025-06-26T10:01:00Z","type":"user","message":{"role":"user","content":"Sidechain"},"isSidechain":true}
"#;

        let file_path = temp_dir.path().join("test.jsonl");
        let mut file = File::create(&file_path).unwrap();
        file.write_all(content.as_bytes()).unwrap();

        // Without exclude
        let result_all = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result_all[0].message_count, 2);

        // With exclude
        let result_filtered =
            load_project_sessions(temp_dir.path().to_string_lossy().to_string(), Some(true))
                .await
                .unwrap();
        assert_eq!(result_filtered[0].message_count, 1);
    }

    #[tokio::test]
    async fn test_load_project_sessions_with_tool_use() {
        let temp_dir = TempDir::new().unwrap();

        let content = r#"{"uuid":"uuid-1","sessionId":"session-1","timestamp":"2025-06-26T10:00:00Z","type":"user","message":{"role":"user","content":"Read file"}}
{"uuid":"uuid-2","sessionId":"session-1","timestamp":"2025-06-26T10:01:00Z","type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"tool_1","name":"Read","input":{}}]}}
"#;

        let file_path = temp_dir.path().join("test.jsonl");
        let mut file = File::create(&file_path).unwrap();
        file.write_all(content.as_bytes()).unwrap();

        let result =
            load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None).await;

        assert!(result.is_ok());
        let sessions = result.unwrap();
        assert!(sessions[0].has_tool_use);
    }

    #[tokio::test]
    async fn test_load_project_sessions_empty_directory() {
        let temp_dir = TempDir::new().unwrap();

        let result =
            load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None).await;

        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_incremental_parsing_on_file_append() {
        use std::io::Write;

        let temp_dir = TempDir::new().unwrap();

        // Initial content with 2 messages
        let initial_content = r#"{"uuid":"uuid-1","sessionId":"session-1","timestamp":"2025-06-26T10:00:00Z","type":"user","message":{"role":"user","content":"Hello"}}
{"uuid":"uuid-2","sessionId":"session-1","timestamp":"2025-06-26T10:01:00Z","type":"assistant","message":{"role":"assistant","content":"Hi there"}}
"#;

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, initial_content).unwrap();

        // First load - creates cache
        let result1 = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result1.len(), 1);
        assert_eq!(result1[0].message_count, 2);

        // Append more messages to the file
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&file_path)
            .unwrap();
        writeln!(file, r#"{{"uuid":"uuid-3","sessionId":"session-1","timestamp":"2025-06-26T10:02:00Z","type":"user","message":{{"role":"user","content":"How are you?"}}}}"#).unwrap();
        writeln!(file, r#"{{"uuid":"uuid-4","sessionId":"session-1","timestamp":"2025-06-26T10:03:00Z","type":"assistant","message":{{"role":"assistant","content":"I'm doing great!"}}}}"#).unwrap();
        drop(file);

        // Second load - should use incremental parsing
        let result2 = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result2.len(), 1);
        assert_eq!(result2[0].message_count, 4); // 2 original + 2 appended
        assert_eq!(result2[0].last_message_time, "2025-06-26T10:03:00Z");
    }

    #[tokio::test]
    async fn idless_rows_keep_the_same_id_across_pages_search_and_navigation() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().join("projects").join("p");
        fs::create_dir_all(&project).unwrap();
        let file = project.join("test.jsonl");
        let path = file.to_string_lossy().into_owned();
        // Claude Code 2.1.346 writes these metadata types without UUIDs.
        // Include a blank line, an escaped prompt and a duplicate row:
        // counting nonempty lines or hashing the decoded text is insufficient.
        let route =
            r#"{"type":"api-request-route","sessionId":"s","timestamp":"2026-01-01T00:00:00Z"}"#;
        let side = r#"{"type":"assistant","sessionId":"s","isSidechain":true,"message":{"role":"assistant","content":"child"}}"#;
        let user = r#"{"type":"user","sessionId":"s","uuid":null,"message":{"role":"user","content":"stable needle\n한글"}}"#;
        let cost = r#"{"type":"cost-state","sessionId":"s","timestamp":"2026-01-01T00:01:00Z"}"#;
        let body = format!("{route}\r\n\n{side}\n{user}\n{route}\r\n{cost}");
        fs::write(&file, &body).unwrap();
        let full = load_session_messages(path.clone()).await.unwrap();
        assert_eq!(full.len(), 5);
        assert_ne!(full[0].uuid, full[3].uuid);
        for (i, row) in full.iter().rev().enumerate() {
            let page = load_session_messages_paginated(path.clone(), i, 1, None)
                .await
                .unwrap();
            assert_eq!(page.messages[0].uuid, row.uuid);
            assert_eq!(
                get_session_message_offset(path.clone(), row.uuid.clone(), None).unwrap(),
                Some(i)
            );
        }
        assert_eq!(
            get_session_message_offset(path.clone(), full[1].uuid.clone(), Some(true)).unwrap(),
            None
        );
        assert_eq!(
            get_session_message_offset(path.clone(), full[0].uuid.clone(), Some(true)).unwrap(),
            Some(3)
        );
        let hits = crate::commands::session::search_session_messages(
            "claude".into(),
            path.clone(),
            "stable needle".into(),
            None,
            Some(true),
            Some(true),
            None,
        )
        .await
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message_uuid, full[2].uuid);
        assert_eq!(hits[0].message_index, 1);
        let global = crate::commands::session::search_messages(
            dir.path().to_string_lossy().into_owned(),
            "stable needle".into(),
            serde_json::json!({}),
            None,
        )
        .await
        .unwrap();
        assert_eq!(global.len(), 1);
        assert_eq!(global[0].uuid, full[2].uuid);

        // A trailing delimiter comes and goes as the writer appends.
        for ending in ["\n", "\r\n"] {
            fs::write(&file, format!("{body}{ending}")).unwrap();
            let last = load_session_messages(path.clone())
                .await
                .unwrap()
                .pop()
                .unwrap();
            assert_eq!(last.uuid, full[4].uuid);
            let head = load_session_messages_paginated(path.clone(), 0, 1, None)
                .await
                .unwrap();
            assert_eq!(head.messages[0].uuid, last.uuid);
            assert_eq!(
                get_session_message_offset(path.clone(), last.uuid, None).unwrap(),
                Some(0)
            );
        }
        fs::write(&file, &body).unwrap();
        let appended = format!("{body}\n{route}\n");
        fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap()
            .write_all(format!("\n{route}\n").as_bytes())
            .unwrap();
        assert_eq!(
            get_session_message_offset(path.clone(), full[2].uuid.clone(), None).unwrap(),
            Some(3)
        );
        fs::write(&file, appended.replace("stable needle", "edited needle")).unwrap();
        assert_eq!(
            get_session_message_offset(path.clone(), full[2].uuid.clone(), None).unwrap(),
            None
        );
        assert_ne!(
            load_session_messages(path).await.unwrap()[2].uuid,
            full[2].uuid
        );
    }

    #[tokio::test]
    async fn idless_rows_distinguish_files_and_never_override_explicit_identifiers() {
        let temp = TempDir::new().unwrap();
        let raw = r#"{"type":"atis-latch","sessionId":"s","timestamp":"2026-01-01T00:00:00Z"}"#;
        let a = create_test_jsonl_file(&temp, "a.jsonl", raw)
            .to_string_lossy()
            .into_owned();
        let b = create_test_jsonl_file(&temp, "b.jsonl", raw)
            .to_string_lossy()
            .into_owned();
        let first = load_session_messages(a.clone())
            .await
            .unwrap()
            .remove(0)
            .uuid;
        let second = load_session_messages(b.clone())
            .await
            .unwrap()
            .remove(0)
            .uuid;
        assert_ne!(first, second);
        assert_eq!(
            get_session_message_offset(b.clone(), first.clone(), None).unwrap(),
            None
        );
        // A real recorded ID may look identical to a derived ID.
        fs::write(
            &b,
            format!(
                "{raw}\n{}\n",
                create_sample_user_message(&first, "s", "explicit")
            ),
        )
        .unwrap();
        assert_eq!(get_session_message_offset(b, first, None).unwrap(), Some(0));
    }

    #[tokio::test]
    async fn test_message_with_missing_uuid_generates_new_one() {
        let temp_dir = TempDir::new().unwrap();

        // Message without uuid
        let content = r#"{"sessionId":"session-1","timestamp":"2025-06-26T10:00:00Z","type":"user","message":{"role":"user","content":"Hello"}}
"#;

        let file_path = temp_dir.path().join("test.jsonl");
        let mut file = File::create(&file_path).unwrap();
        file.write_all(content.as_bytes()).unwrap();

        let result = load_session_messages(file_path.to_string_lossy().to_string()).await;

        assert!(result.is_ok());
        let messages = result.unwrap();
        assert_eq!(messages.len(), 1);
        // Should have a generated UUID
        assert_ne!(messages[0].uuid, "");
        assert!(messages[0].uuid.contains("-line-"));
    }

    #[tokio::test]
    async fn test_message_with_missing_session_id() {
        let temp_dir = TempDir::new().unwrap();

        // Message without sessionId
        let content = r#"{"uuid":"uuid-1","timestamp":"2025-06-26T10:00:00Z","type":"user","message":{"role":"user","content":"Hello"}}
"#;

        let file_path = temp_dir.path().join("test.jsonl");
        let mut file = File::create(&file_path).unwrap();
        file.write_all(content.as_bytes()).unwrap();

        let result = load_session_messages(file_path.to_string_lossy().to_string()).await;

        assert!(result.is_ok());
        let messages = result.unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id, "unknown-session");
    }

    #[tokio::test]
    async fn test_assistant_message_with_usage_stats() {
        let temp_dir = TempDir::new().unwrap();

        let content = r#"{"uuid":"uuid-1","sessionId":"session-1","timestamp":"2025-06-26T10:00:00Z","type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Hello!"}],"id":"msg_123","model":"claude-opus-4-20250514","stop_reason":"end_turn","usage":{"input_tokens":100,"output_tokens":50,"cache_creation_input_tokens":20,"cache_read_input_tokens":10}}}
"#;

        let file_path = temp_dir.path().join("test.jsonl");
        let mut file = File::create(&file_path).unwrap();
        file.write_all(content.as_bytes()).unwrap();

        let result = load_session_messages(file_path.to_string_lossy().to_string()).await;

        assert!(result.is_ok());
        let messages = result.unwrap();
        assert_eq!(messages.len(), 1);

        let msg = &messages[0];
        assert_eq!(msg.role, Some("assistant".to_string()));
        assert_eq!(msg.message_id, Some("msg_123".to_string()));
        assert_eq!(msg.model, Some("claude-opus-4-20250514".to_string()));
        assert_eq!(msg.stop_reason, Some("end_turn".to_string()));

        let usage = msg.usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.output_tokens, Some(50));
        assert_eq!(usage.cache_creation_input_tokens, Some(20));
        assert_eq!(usage.cache_read_input_tokens, Some(10));
    }

    #[tokio::test]
    async fn test_session_summary_fallback_first_user_message() {
        let temp_dir = TempDir::new().unwrap();

        // Session with no summary but has user messages
        let content = r#"{"uuid":"uuid-1","sessionId":"session-1","timestamp":"2025-06-26T10:00:00Z","type":"user","message":{"role":"user","content":"Hello, can you help me?"}}
{"uuid":"uuid-2","sessionId":"session-1","timestamp":"2025-06-26T10:01:00Z","type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Of course!"}]}}
"#;

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].summary,
            Some("Hello, can you help me?".to_string())
        );
    }

    #[tokio::test]
    async fn test_session_summary_fallback_first_assistant_text() {
        let temp_dir = TempDir::new().unwrap();

        // Session with no summary, no user messages, but has assistant text
        let content = r#"{"uuid":"uuid-1","sessionId":"session-1","timestamp":"2025-06-26T10:00:00Z","type":"assistant","message":{"role":"assistant","content":"This is a resume of a previous conversation about Rust programming"}}
"#;

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].summary,
            Some("This is a resume of a previous conversation about Rust programming".to_string())
        );
    }

    #[tokio::test]
    async fn test_session_summary_fallback_last_user_message() {
        let temp_dir = TempDir::new().unwrap();

        // Session with command message (not genuine text), followed by real user message
        let content = r#"{"uuid":"uuid-1","sessionId":"session-1","timestamp":"2025-06-26T10:00:00Z","type":"user","message":{"role":"user","content":"<command-message>init is analyzing...</command-message>\n<command-name>/init</command-name>"}}
{"uuid":"uuid-2","sessionId":"session-1","timestamp":"2025-06-26T10:01:00Z","type":"user","message":{"role":"user","content":"Can you review this code?"}}
"#;

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        // Should use last_user_content as fallback since first is a command
        assert_eq!(
            result[0].summary,
            Some("Can you review this code?".to_string())
        );
    }

    #[tokio::test]
    async fn test_session_summary_fallback_incremental_preserves_values() {
        let temp_dir = TempDir::new().unwrap();

        // Initial content with user message
        let initial_content = r#"{"uuid":"uuid-1","sessionId":"session-1","timestamp":"2025-06-26T10:00:00Z","type":"user","message":{"role":"user","content":"Initial question here"}}
{"uuid":"uuid-2","sessionId":"session-1","timestamp":"2025-06-26T10:01:00Z","type":"assistant","message":{"role":"assistant","content":"Answer to the question"}}
"#;

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, initial_content).unwrap();

        // First load - creates cache with fallback values
        let result1 = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result1.len(), 1);
        assert_eq!(
            result1[0].summary,
            Some("Initial question here".to_string())
        );

        // Append more messages (no summary or user messages in new content)
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&file_path)
            .unwrap();
        use std::io::Write;
        writeln!(
            file,
            r#"{{"uuid":"uuid-3","sessionId":"session-1","timestamp":"2025-06-26T10:02:00Z","type":"assistant","message":{{"role":"assistant","content":"More content"}}}}"#
        )
        .unwrap();
        drop(file);

        // Second load - should preserve the fallback value from cache
        let result2 = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result2.len(), 1);
        assert_eq!(result2[0].message_count, 3);
        assert_eq!(
            result2[0].summary,
            Some("Initial question here".to_string())
        );
    }

    #[tokio::test]
    async fn test_extract_assistant_text_with_string_content() {
        let temp_dir = TempDir::new().unwrap();

        // Assistant message with string content (not array)
        let content = r#"{"uuid":"uuid-1","sessionId":"session-1","timestamp":"2025-06-26T10:00:00Z","type":"assistant","message":{"role":"assistant","content":"This is a string content message that should be extracted"}}
"#;

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        // Should extract string content, not just array content
        assert!(result[0].summary.is_some());
        assert!(result[0]
            .summary
            .as_ref()
            .unwrap()
            .contains("string content message"));
    }

    #[tokio::test]
    async fn test_extract_assistant_text_min_length() {
        let temp_dir = TempDir::new().unwrap();

        // Assistant message with very short text (< 10 chars, should be ignored)
        let content = r#"{"uuid":"uuid-1","sessionId":"session-1","timestamp":"2025-06-26T10:00:00Z","type":"assistant","message":{"role":"assistant","content":"Short"}}
{"uuid":"uuid-2","sessionId":"session-1","timestamp":"2025-06-26T10:01:00Z","type":"user","message":{"role":"user","content":"User fallback message"}}
"#;

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        // Should fall back to user message since assistant text is too short
        assert_eq!(result[0].summary, Some("User fallback message".to_string()));
    }

    fn create_sample_rename_message(name: &str) -> String {
        format!(
            r#"{{"type":"system","subtype":"local_command","content":"<local-command-stdout>Session renamed to: {name}</local-command-stdout>","timestamp":"2025-06-26T10:05:00Z","sessionId":"session-1"}}"#
        )
    }

    #[tokio::test]
    async fn test_should_extract_rename_from_system_message() {
        let temp_dir = TempDir::new().unwrap();

        let content = format!(
            "{}\n{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello"),
            create_sample_assistant_message("uuid-2", "session-1", "Hi there!"),
            create_sample_rename_message("MyProject")
        );

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].summary, Some("MyProject".to_string()));
    }

    #[tokio::test]
    async fn test_should_use_last_rename_when_multiple() {
        let temp_dir = TempDir::new().unwrap();

        let content = format!(
            "{}\n{}\n{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello"),
            create_sample_assistant_message("uuid-2", "session-1", "Hi there!"),
            create_sample_rename_message("Alpha"),
            create_sample_rename_message("Beta")
        );

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].summary, Some("Beta".to_string()));
    }

    #[tokio::test]
    async fn test_should_prioritize_rename_over_other_summaries() {
        let temp_dir = TempDir::new().unwrap();

        let content = format!(
            "{}\n{}\n{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello"),
            create_sample_assistant_message("uuid-2", "session-1", "Hi there!"),
            create_sample_summary_message("Auto summary"),
            create_sample_rename_message("Custom Name")
        );

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        // Rename takes priority over summary message
        assert_eq!(result[0].summary, Some("Custom Name".to_string()));
    }

    #[tokio::test]
    async fn test_should_fallback_to_existing_summary() {
        let temp_dir = TempDir::new().unwrap();

        // No rename message — should use first user content as summary
        let content = format!(
            "{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello world"),
            create_sample_assistant_message("uuid-2", "session-1", "Hi there!")
        );

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].summary, Some("Hello world".to_string()));
    }

    #[tokio::test]
    async fn test_should_not_count_system_as_message() {
        let temp_dir = TempDir::new().unwrap();

        let content = format!(
            "{}\n{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello"),
            create_sample_assistant_message("uuid-2", "session-1", "Hi there!"),
            create_sample_rename_message("MyProject")
        );

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        // System message should not be counted
        assert_eq!(result[0].message_count, 2);
    }

    #[tokio::test]
    async fn test_should_ignore_empty_rename() {
        let temp_dir = TempDir::new().unwrap();

        let content = format!(
            "{}\n{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello world"),
            create_sample_assistant_message("uuid-2", "session-1", "Hi there!"),
            r#"{"type":"system","subtype":"local_command","content":"<local-command-stdout>Session renamed to: </local-command-stdout>","timestamp":"2025-06-26T10:05:00Z","sessionId":"session-1"}"#
        );

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        // Empty rename should be ignored, falls back to first user content
        assert_eq!(result[0].summary, Some("Hello world".to_string()));
    }

    #[test]
    fn test_extract_rename_from_content() {
        // Valid rename
        let content = serde_json::json!(
            "<local-command-stdout>Session renamed to: MyProject</local-command-stdout>"
        );
        assert_eq!(
            extract_rename_from_content(&content),
            Some("MyProject".to_string())
        );

        // Empty name
        let content =
            serde_json::json!("<local-command-stdout>Session renamed to: </local-command-stdout>");
        assert_eq!(extract_rename_from_content(&content), None);

        // Not a rename message
        let content =
            serde_json::json!("<local-command-stdout>Some other command</local-command-stdout>");
        assert_eq!(extract_rename_from_content(&content), None);

        // Non-string content
        let content = serde_json::json!(42);
        assert_eq!(extract_rename_from_content(&content), None);

        // Name with special characters
        let content = serde_json::json!(
            "<local-command-stdout>Session renamed to: My [Project] v2.0</local-command-stdout>"
        );
        assert_eq!(
            extract_rename_from_content(&content),
            Some("My [Project] v2.0".to_string())
        );
    }

    #[tokio::test]
    async fn test_phase2_rename_beyond_metadata_lines() {
        let temp_dir = TempDir::new().unwrap();

        // Build a fixture with > METADATA_PHASE_LINES (100) to force Phase 2 parsing
        let mut content = String::new();
        for i in 1..=60 {
            content.push_str(&format!(
                "{}\n",
                create_sample_user_message(
                    &format!("uuid-u{i}"),
                    "session-1",
                    &format!("User message {i}")
                )
            ));
            content.push_str(&format!(
                "{}\n",
                create_sample_assistant_message(
                    &format!("uuid-a{i}"),
                    "session-1",
                    &format!("Assistant reply {i}")
                )
            ));
        }
        // Append rename message after line 120 (beyond METADATA_PHASE_LINES=100)
        content.push_str(&format!("{}\n", create_sample_rename_message("LateRename")));

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        // Rename in Phase 2 (beyond metadata lines) should still be detected
        assert_eq!(result[0].summary, Some("LateRename".to_string()));
        // System message should not be counted (60 user + 60 assistant = 120)
        assert_eq!(result[0].message_count, 120);
    }

    #[tokio::test]
    async fn test_incremental_append_then_rename() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("test.jsonl");

        // Initial content — populate cache
        let mut content = String::new();
        for i in 1..=5 {
            content.push_str(&format!(
                "{}\n",
                create_sample_user_message(
                    &format!("uuid-u{i}"),
                    "session-1",
                    &format!("Message {i}")
                )
            ));
        }
        std::fs::write(&file_path, &content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].summary, Some("Message 1".to_string()));
        assert_eq!(result[0].message_count, 5);

        // Append a rename message — triggers incremental parsing
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&file_path)
            .unwrap();
        writeln!(file, "{}", create_sample_rename_message("AppendedRename")).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        // Incremental parse should pick up the rename
        assert_eq!(result[0].summary, Some("AppendedRename".to_string()));
        // System message not counted
        assert_eq!(result[0].message_count, 5);
    }

    fn create_sample_custom_title_message(name: &str) -> String {
        format!(r#"{{"type":"custom-title","customTitle":"{name}","sessionId":"session-1"}}"#)
    }

    fn create_sample_agent_name_message(name: &str) -> String {
        format!(r#"{{"type":"agent-name","agentName":"{name}","sessionId":"session-1"}}"#)
    }

    #[tokio::test]
    async fn test_should_extract_rename_from_branch_custom_title() {
        let temp_dir = TempDir::new().unwrap();

        let content = format!(
            "{}\n{}\n{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello"),
            create_sample_assistant_message("uuid-2", "session-1", "Hi there!"),
            create_sample_custom_title_message("HC1-migration"),
            create_sample_agent_name_message("HC1-migration")
        );

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].summary, Some("HC1-migration".to_string()));
        assert!(result[0].is_renamed);
        // custom-title and agent-name lines should not be counted as messages
        assert_eq!(result[0].message_count, 2);
    }

    #[tokio::test]
    async fn test_should_use_last_naming_event_regardless_of_kind() {
        let temp_dir = TempDir::new().unwrap();

        // /branch (custom-title) happens, then a later /rename overrides it
        let content = format!(
            "{}\n{}\n{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello"),
            create_sample_assistant_message("uuid-2", "session-1", "Hi there!"),
            create_sample_custom_title_message("BranchName"),
            create_sample_rename_message("LaterRename")
        );

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        // Whichever naming event is chronologically last in the file wins
        assert_eq!(result[0].summary, Some("LaterRename".to_string()));
    }

    #[tokio::test]
    async fn test_should_ignore_empty_custom_title() {
        let temp_dir = TempDir::new().unwrap();

        let content = format!(
            "{}\n{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello world"),
            create_sample_assistant_message("uuid-2", "session-1", "Hi there!"),
            r#"{"type":"custom-title","customTitle":"","sessionId":"session-1"}"#
        );

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].summary, Some("Hello world".to_string()));
    }

    #[test]
    fn test_try_extract_custom_title() {
        assert_eq!(
            try_extract_custom_title("custom-title", Some("MyTitle")),
            Some("MyTitle".to_string())
        );
        // Wrong message type
        assert_eq!(
            try_extract_custom_title("agent-name", Some("MyTitle")),
            None
        );
        // Missing value
        assert_eq!(try_extract_custom_title("custom-title", None), None);
        // Empty/whitespace value
        assert_eq!(try_extract_custom_title("custom-title", Some("   ")), None);
    }

    #[tokio::test]
    async fn test_phase2_custom_title_beyond_metadata_lines() {
        let temp_dir = TempDir::new().unwrap();

        // Build a fixture with > METADATA_PHASE_LINES (100) to force Phase 2 parsing
        let mut content = String::new();
        for i in 1..=60 {
            content.push_str(&format!(
                "{}\n",
                create_sample_user_message(
                    &format!("uuid-u{i}"),
                    "session-1",
                    &format!("User message {i}")
                )
            ));
            content.push_str(&format!(
                "{}\n",
                create_sample_assistant_message(
                    &format!("uuid-a{i}"),
                    "session-1",
                    &format!("Assistant reply {i}")
                )
            ));
        }
        // Append custom-title after line 120 (beyond METADATA_PHASE_LINES=100)
        content.push_str(&format!(
            "{}\n",
            create_sample_custom_title_message("LateBranchTitle")
        ));

        let file_path = temp_dir.path().join("test.jsonl");
        std::fs::write(&file_path, content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].summary, Some("LateBranchTitle".to_string()));
        assert_eq!(result[0].message_count, 120);
    }

    #[tokio::test]
    async fn test_incremental_append_then_custom_title() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("test.jsonl");

        let mut content = String::new();
        for i in 1..=5 {
            content.push_str(&format!(
                "{}\n",
                create_sample_user_message(
                    &format!("uuid-u{i}"),
                    "session-1",
                    &format!("Message {i}")
                )
            ));
        }
        std::fs::write(&file_path, &content).unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].summary, Some("Message 1".to_string()));
        assert_eq!(result[0].message_count, 5);

        // Append a /branch custom-title event — triggers incremental parsing
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&file_path)
            .unwrap();
        writeln!(
            file,
            "{}",
            create_sample_custom_title_message("AppendedBranchTitle")
        )
        .unwrap();

        let result = load_project_sessions(temp_dir.path().to_string_lossy().to_string(), None)
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].summary, Some("AppendedBranchTitle".to_string()));
        assert_eq!(result[0].message_count, 5);
    }

    #[test]
    fn workflow_run_id_for_detects_workflow_layout_only() {
        assert_eq!(
            workflow_run_id_for(Path::new(
                "/p/abc/subagents/workflows/wf_1a198a78-3be/agent-x.jsonl"
            )),
            Some("wf_1a198a78-3be".to_string())
        );
        // Flat subagents are not workflow-scoped.
        assert_eq!(
            workflow_run_id_for(Path::new("/p/abc/subagents/agent-x.jsonl")),
            None
        );
    }

    /// The canonical folder a test's files are read inside.
    fn canonical(dir: &TempDir) -> PathBuf {
        dir.path().canonicalize().unwrap()
    }

    #[test]
    fn read_subagent_tool_use_id_reads_meta_json() {
        let dir = TempDir::new().unwrap();
        let meta = dir.path().join("agent-x.meta.json");
        std::fs::write(
            &meta,
            r#"{"agentType":"task","description":"d","toolUseId":"toolu_123"}"#,
        )
        .unwrap();
        assert_eq!(
            read_subagent_tool_use_id(&meta, &canonical(&dir)),
            Some("toolu_123".to_string())
        );
    }

    #[test]
    fn read_subagent_tool_use_id_none_when_missing_invalid_or_empty() {
        let dir = TempDir::new().unwrap();
        // Missing file.
        assert_eq!(
            read_subagent_tool_use_id(&dir.path().join("nope.meta.json"), &canonical(&dir)),
            None
        );
        // Present but no toolUseId (older meta or different shape).
        let meta = dir.path().join("agent-y.meta.json");
        std::fs::write(&meta, r#"{"agentType":"task"}"#).unwrap();
        assert_eq!(read_subagent_tool_use_id(&meta, &canonical(&dir)), None);
        // Empty toolUseId is treated as absent.
        let meta_empty = dir.path().join("agent-z.meta.json");
        std::fs::write(&meta_empty, r#"{"toolUseId":""}"#).unwrap();
        assert_eq!(
            read_subagent_tool_use_id(&meta_empty, &canonical(&dir)),
            None
        );
        // Invalid JSON is non-fatal.
        let meta_bad = dir.path().join("agent-bad.meta.json");
        std::fs::write(&meta_bad, "not json").unwrap();
        assert_eq!(read_subagent_tool_use_id(&meta_bad, &canonical(&dir)), None);
    }

    #[cfg(unix)]
    #[test]
    fn read_subagent_tool_use_id_rejects_symlink() {
        let dir = TempDir::new().unwrap();
        let real = dir.path().join("real.meta.json");
        std::fs::write(&real, r#"{"toolUseId":"toolu_real"}"#).unwrap();
        let link = dir.path().join("agent-link.meta.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(read_subagent_tool_use_id(&link, &canonical(&dir)), None);
    }

    /// A read that keeps failing ends a metadata scan: `BufRead::lines`
    /// returns the same error again (every read of a directory fails), so a
    /// scan that skipped it never returned. A line that is not UTF-8 is
    /// still skipped.
    #[test]
    fn test_session_lines_end_at_a_read_error() {
        struct Unreadable;
        impl std::io::Read for Unreadable {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("unreadable"))
            }
        }
        assert_eq!(session_lines(BufReader::new(Unreadable)).count(), 0);
        let mixed: &[u8] = b"one\n\xff\ntwo\n";
        assert_eq!(session_lines(mixed).collect::<Vec<_>>(), ["one", "two"]);
    }

    #[tokio::test]
    async fn provider_uri_sessions_have_no_subagents_to_load() {
        // Virtual ids name database rows, not files. There is no subagent
        // folder to scan, and reporting a path error on every selection made
        // these conversations look broken.
        let subagents = get_session_subagents("cursor://composer-123".to_string())
            .await
            .unwrap();
        assert!(subagents.is_empty());
    }

    /// #848: a Crush sub-agent run is a child `sessions` row (id
    /// `<assistant message id>$$<tool call id>`), listed by the panel under
    /// its parent and linked to the call that spawned it.
    #[tokio::test]
    #[serial_test::serial]
    async fn crush_sub_agent_runs_are_listed_under_their_parent_session() {
        let home = crate::test_utils::SandboxHome::new();
        let project = home.path().join("projects").join("demo");
        let crush_dir = project.join(".crush");
        std::fs::create_dir_all(&crush_dir).unwrap();
        let conn = rusqlite::Connection::open(crush_dir.join("crush.db")).unwrap();
        let child = "24ecc5a7-0f0c-4e0e-b40d-7b761f8a3b9a$$call_ff2c87f7";
        let parent = "956a8b87-8531-43e9-9ee4-6ff155f9a29b";
        conn.execute_batch(&format!(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, parent_session_id TEXT, title TEXT NOT NULL,
                 updated_at INTEGER NOT NULL, created_at INTEGER NOT NULL);
             CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
                 parts TEXT NOT NULL default '[]', created_at INTEGER NOT NULL);
             INSERT INTO sessions VALUES ('{parent}', NULL, 'Demo session', 1795577949, 1795577949);
             INSERT INTO sessions VALUES ('{child}', '{parent}', 'Lister', 1795577950, 1795577949);
             INSERT INTO messages VALUES ('m1', '{child}', 'user',
                 '[{{\"type\":\"text\",\"data\":{{\"text\":\"Enumerate the src directory (sub task)\"}}}}]', 1795577949);"
        ))
        .unwrap();
        drop(conn);

        let session = format!("crush://{}#{parent}", project.display());
        let subagents = get_session_subagents(session).await.unwrap();
        assert_eq!(subagents.len(), 1);
        assert_eq!(subagents[0].agent_id, child);
        assert_eq!(
            subagents[0].file_path,
            format!("crush://{}#{child}", project.display())
        );
        assert_eq!(subagents[0].tool_use_id.as_deref(), Some("call_ff2c87f7"));
        assert_eq!(subagents[0].message_count, 1);
        assert_eq!(subagents[0].summary.as_deref(), Some("Lister"));

        // The run itself has no runs, and a path without a session id none.
        let child_session = subagents[0].file_path.clone();
        assert!(get_session_subagents(child_session)
            .await
            .unwrap()
            .is_empty());
        assert!(
            get_session_subagents(format!("crush://{}", project.display()))
                .await
                .unwrap()
                .is_empty()
        );
    }
}
