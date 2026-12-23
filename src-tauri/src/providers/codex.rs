use super::scan_report::ScanReport;
use super::ProviderInfo;
use crate::models::{ClaudeMessage, ClaudeProject, ClaudeSession};
use crate::utils::{build_provider_message, estimate_message_count_from_size, par_map_bounded};
use chrono::{DateTime, Utc};
use memchr::{memchr_iter, memmem};
use memmap2::Mmap;
use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::path::PathBuf;
use walkdir::WalkDir;

use crate::commands::session::NativeRenameResult;

const STATE_DB_FILENAME: &str = "state_5.sqlite";

/// Detect Codex CLI installation
pub fn detect() -> Option<ProviderInfo> {
    let base_path = get_base_path()?;
    let sessions_path = Path::new(&base_path).join("sessions");
    let archived_sessions_path = Path::new(&base_path).join("archived_sessions");

    Some(ProviderInfo {
        id: "codex".to_string(),
        display_name: "Codex CLI".to_string(),
        base_path: base_path.clone(),
        is_available: (sessions_path.exists() && sessions_path.is_dir())
            || (archived_sessions_path.exists() && archived_sessions_path.is_dir()),
    })
}

/// Get the Codex base path
pub fn get_base_path() -> Option<String> {
    // Check $CODEX_HOME first
    if let Ok(codex_home) = std::env::var("CODEX_HOME") {
        let path = PathBuf::from(&codex_home);
        if path.exists() {
            return Some(codex_home);
        }
    }

    // Default: ~/.codex
    let home = crate::utils::home_dir()?;
    let codex_path = home.join(".codex");
    if codex_path.exists() {
        Some(codex_path.to_string_lossy().to_string())
    } else {
        None
    }
}

fn get_sessions_dir() -> Result<PathBuf, String> {
    let base_path = get_base_path().ok_or_else(|| "Codex not found".to_string())?;
    Ok(Path::new(&base_path).join("sessions"))
}

fn get_archived_sessions_dir() -> Result<PathBuf, String> {
    let base_path = get_base_path().ok_or_else(|| "Codex not found".to_string())?;
    Ok(Path::new(&base_path).join("archived_sessions"))
}

fn get_existing_session_dirs() -> Result<Vec<PathBuf>, String> {
    let sessions_dir = get_sessions_dir()?;
    let archived_sessions_dir = get_archived_sessions_dir()?;

    Ok([sessions_dir, archived_sessions_dir]
        .into_iter()
        .filter(|path| path.exists() && path.is_dir())
        .collect())
}

// Codex generates these filenames itself, always lowercase — a
// case-insensitive comparison would accept files Codex never writes.
#[allow(clippy::case_sensitive_file_extension_comparisons)]
pub(crate) fn is_rollout_jsonl(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.starts_with("rollout-")
                && (name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"))
        })
}

// Lowercase only, as in `is_rollout_jsonl`.
#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn is_compressed_rollout(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".jsonl.zst"))
}

/// Discovery filter for session walkers: accepts every rollout
/// [`is_rollout_jsonl`] does, but skips a compressed `.jsonl.zst` whose plain
/// `.jsonl` twin exists — Codex materializes the plain file for appends, so
/// the plain one is the current version and listing both would duplicate the
/// session.
pub(crate) fn is_discoverable_rollout(path: &Path) -> bool {
    if !is_rollout_jsonl(path) {
        return false;
    }
    if is_compressed_rollout(path) {
        // "rollout-….jsonl.zst" → "rollout-….jsonl"
        let plain = path.with_extension("");
        if plain.exists() {
            return false;
        }
    }
    true
}

/// Every whole-file rollout load, for tests that bound how often it happens.
#[cfg(test)]
pub(crate) static FULL_READS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Every prefix lookup, for the same purpose (plain or compressed).
#[cfg(test)]
pub(crate) static STREAMED_READS: std::sync::Mutex<Vec<PathBuf>> =
    std::sync::Mutex::new(Vec::new());

/// Keep the same source-line numbers as `find_line_ranges`: skip empty LF
/// records, count malformed records, preserve a final unterminated record.
fn read_all_rollout_lines(
    path: &Path,
    file: &fs::File,
    limit: Option<u64>,
    mut visit: impl FnMut(usize, &[u8]),
) -> Result<(), String> {
    #[cfg(test)]
    FULL_READS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(path.to_path_buf());
    let mut index = 0;
    visit_open_lines(path, file, limit, |line| {
        if !line.is_empty() {
            visit(index, line);
            index += 1;
        }
        true
    })
}

/// Return true when `session_path` is a Codex rollout JSONL inside the active
/// or archived session roots.
pub fn is_session_path(session_path: &str) -> bool {
    let path = Path::new(session_path);
    validate_session_path(path, session_path)
        .map(|canonical_path| is_rollout_jsonl(&canonical_path))
        .unwrap_or(false)
}

fn validate_session_path(session_path: &Path, raw_session_path: &str) -> Result<PathBuf, String> {
    let canonical_session = session_path
        .canonicalize()
        .map_err(|e| format!("Failed to resolve session path: {e}"))?;

    let mut canonical_session_dirs = Vec::new();
    for dir in [get_sessions_dir()?, get_archived_sessions_dir()?] {
        if !dir.exists() || !dir.is_dir() {
            continue;
        }
        canonical_session_dirs.push(
            dir.canonicalize()
                .map_err(|e| format!("Failed to resolve Codex session directory: {e}"))?,
        );
    }

    if canonical_session_dirs.is_empty() {
        return Err("No Codex session directories found".to_string());
    }

    let is_allowed = canonical_session_dirs
        .iter()
        .any(|allowed_dir| canonical_session.starts_with(allowed_dir));

    if !is_allowed {
        return Err(format!(
            "Session path is outside Codex session directories: {raw_session_path}"
        ));
    }

    Ok(canonical_session)
}

/// Session metadata extracted from rollout files. `pub(crate)` so providers
/// that share the Codex rollout format (e.g. Open Interpreter) can reuse the
/// extractors below.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct SessionInfo {
    pub(crate) session_id: String,
    pub(crate) cwd: Option<String>,
    #[allow(dead_code)]
    pub(crate) model: Option<String>,
    pub(crate) message_count: usize,
    pub(crate) first_message_time: String,
    pub(crate) last_message_time: String,
    pub(crate) last_modified: String,
    pub(crate) file_path: String,
    pub(crate) has_tool_use: bool,
    pub(crate) summary: Option<String>,
}

/// Lightweight metadata used by project-level scans.
pub(crate) struct ProjectScanInfo {
    pub(crate) cwd: Option<String>,
    pub(crate) message_count: usize,
    pub(crate) last_modified: String,
}

/// Scan Codex projects from a specific base path.
pub fn scan_projects_from_path(base_path: &str) -> Result<Vec<ClaudeProject>, String> {
    scan_projects_from_path_reporting(base_path, &ScanReport::default())
}

/// [`scan_projects_from_path`], recording in `report` the session
/// directories and rollouts it could not read.
fn scan_projects_from_path_reporting(
    base_path: &str,
    report: &ScanReport,
) -> Result<Vec<ClaudeProject>, String> {
    crate::utils::require_absolute_path(base_path, "Codex base path")?;
    let base = Path::new(base_path);

    let session_dirs = [base.join("sessions"), base.join("archived_sessions")];
    let rollouts = discover_rollouts(&session_dirs, report);
    // Opening a large history dominates cold startup. Bound concurrent reads,
    // retain the same discovery and error rules as the session list, and
    // never parse full transcripts just to enumerate projects.
    let infos = par_map_bounded(rollouts, |path| {
        report.read(&path, extract_project_scan_info(&path))
    });
    let mut by_cwd = HashMap::new();
    for info in infos.into_iter().flatten() {
        let cwd = info.cwd.unwrap_or_else(|| "unknown".to_string());
        let project = by_cwd.entry(cwd).or_insert_with_key(|cwd| ClaudeProject {
            name: Path::new(cwd)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| cwd.clone()),
            path: format!("codex://{cwd}"),
            actual_path: cwd.clone(),
            session_count: 0,
            message_count: 0,
            last_modified: String::new(),
            git_info: None,
            provider: Some("codex".to_string()),
            storage_type: None,
            custom_directory_label: None,
        });
        project.session_count += 1;
        project.message_count += info.message_count;
        if info.last_modified > project.last_modified {
            project.last_modified = info.last_modified;
        }
    }
    let mut projects: Vec<_> = by_cwd.into_values().collect();
    projects.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
    Ok(projects)
}

/// Scan Codex projects from the default location.
pub fn scan_projects() -> Result<Vec<ClaudeProject>, String> {
    scan_projects_reporting(&ScanReport::default())
}

/// [`scan_projects`], recording in `report` what it could not read.
pub(crate) fn scan_projects_reporting(report: &ScanReport) -> Result<Vec<ClaudeProject>, String> {
    let base = get_base_path().ok_or("Codex base path not found")?;
    scan_projects_from_path_reporting(&base, report)
}

/// Load sessions for a Codex project (filtered by cwd)
pub fn load_sessions(
    project_path: &str,
    _exclude_sidechain: bool,
) -> Result<Vec<ClaudeSession>, String> {
    load_sessions_reporting(project_path, &ScanReport::default())
}

/// [`load_sessions`], recording in `report` the session directories and
/// rollouts it could not read: a rollout that cannot be read may belong to
/// the project.
pub(crate) fn load_sessions_reporting(
    project_path: &str,
    report: &ScanReport,
) -> Result<Vec<ClaudeSession>, String> {
    let session_dirs = get_existing_session_dirs()?;
    let title_index = get_base_path()
        .map(|base_path| load_native_title_index(&base_path))
        .unwrap_or_default();

    if session_dirs.is_empty() {
        return Ok(vec![]);
    }

    // Extract cwd from virtual path "codex://{cwd}"
    let target_cwd = project_path
        .strip_prefix("codex://")
        .unwrap_or(project_path);

    let mut sessions: Vec<ClaudeSession> = discover_rollouts(&session_dirs, report)
        .par_iter()
        .filter_map(|rollout_path| {
            if !cwd_lookup_allows(rollout_path, target_cwd) {
                return None;
            }

            let info = report.read(rollout_path, extract_session_info(rollout_path))?;
            if info.cwd.as_deref().unwrap_or("unknown") != target_cwd {
                return None;
            }

            Some(to_claude_session(info, target_cwd, &title_index))
        })
        .collect();

    sort_newest_first(&mut sessions);
    Ok(sessions)
}

/// Every project's sessions from a single pass over the rollouts, keyed by
/// cwd; each list holds what [`load_sessions`] returns for that project. For
/// callers that need all projects: calling [`load_sessions`] for each one
/// rescans every rollout once per project.
#[cfg(test)]
pub(crate) fn load_sessions_by_cwd() -> Result<HashMap<String, Vec<ClaudeSession>>, String> {
    load_sessions_by_cwd_reporting(&ScanReport::default())
}

pub(crate) fn load_sessions_by_cwd_reporting(
    report: &ScanReport,
) -> Result<HashMap<String, Vec<ClaudeSession>>, String> {
    let session_dirs = get_existing_session_dirs()?;
    let title_index = get_base_path()
        .map(|base_path| load_native_title_index(&base_path))
        .unwrap_or_default();

    let sessions: Vec<(String, ClaudeSession)> = discover_rollouts(&session_dirs, report)
        .par_iter()
        .filter_map(|rollout_path| {
            let info = report.read(rollout_path, extract_session_info(rollout_path))?;
            let cwd = info.cwd.clone().unwrap_or_else(|| "unknown".to_string());
            if !cwd_lookup_allows(rollout_path, &cwd) {
                return None;
            }
            let session = to_claude_session(info, &cwd, &title_index);
            Some((cwd, session))
        })
        .collect();

    let mut by_cwd: HashMap<String, Vec<ClaudeSession>> = HashMap::new();
    for (cwd, session) in sessions {
        by_cwd.entry(cwd).or_default().push(session);
    }
    for sessions in by_cwd.values_mut() {
        sort_newest_first(sessions);
    }
    Ok(by_cwd)
}

/// Whether the cwd lookup lets `rollout_path` be listed under `cwd`. The
/// lookup takes the first `session_meta` that carries a cwd, while the full
/// parse reads only the first `session_meta`. Both session loaders ask this, so
/// they agree on which project a rollout belongs to. A failed lookup does not
/// exclude: the full parse reports the damage.
///
/// Real records: in 2,462 rollouts (`cli_version` 0.98.0 to 0.171.0-alpha.13.2)
/// every first `session_meta` carried a cwd, 426 files had more than one
/// `session_meta`, and none had no `session_meta`. So the two never disagreed
/// there.
pub(crate) fn cwd_lookup_allows(rollout_path: &Path, cwd: &str) -> bool {
    !matches!(extract_session_cwd(rollout_path), Ok(Some(found)) if found != cwd)
}

/// Resolve each real root once for a complete stats scan. As in
/// `discover_rollouts`, do not follow a link at the session directory.
pub(crate) fn stats_roots() -> Vec<PathBuf> {
    get_existing_session_dirs()
        .unwrap_or_default()
        .into_iter()
        .filter(|dir| fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()))
        .filter_map(|dir| dir.canonicalize().ok())
        .collect()
}

pub(crate) fn discover_rollouts(session_dirs: &[PathBuf], report: &ScanReport) -> Vec<PathBuf> {
    session_dirs
        .iter()
        .filter(|path| {
            report
                .symlink_metadata(path)
                .is_some_and(|metadata| metadata.file_type().is_dir())
        })
        .flat_map(|session_dir| {
            report
                .walk(WalkDir::new(session_dir).min_depth(1))
                .filter(|e| e.file_type().is_file())
                .filter(|e| is_discoverable_rollout(e.path()))
                .map(walkdir::DirEntry::into_path)
        })
        .collect()
}

fn to_claude_session(
    info: SessionInfo,
    cwd: &str,
    title_index: &HashMap<String, String>,
) -> ClaudeSession {
    let native_title = title_index.get(&info.session_id);
    ClaudeSession {
        session_id: info.file_path.clone(),
        actual_session_id: info.session_id,
        file_path: info.file_path,
        project_name: Path::new(cwd)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
        message_count: info.message_count,
        first_message_time: info.first_message_time,
        last_message_time: info.last_message_time,
        last_modified: info.last_modified,
        has_tool_use: info.has_tool_use,
        has_errors: false,
        summary: native_title.cloned().or(info.summary),
        is_renamed: native_title.is_some(),
        provider: Some("codex".to_string()),
        storage_type: None,
        entrypoint: None,
    }
}

fn sort_newest_first(sessions: &mut [ClaudeSession]) {
    sessions.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
}

mod decode;
mod evidence;
mod global_search;
pub(crate) mod window;
pub(crate) use decode::visit_search_messages;
pub use global_search::search;
pub(super) use global_search::{rollout_content_matches, RolloutQuery, SEARCH_BATCH};

pub(crate) fn search_rollout_path(session_path: &str) -> Result<PathBuf, String> {
    let path = validate_session_path(Path::new(session_path), session_path)?;
    if path.extension().and_then(|s| s.to_str()) != Some("jsonl") && !is_compressed_rollout(&path) {
        return Err("Expected a Codex rollout".into());
    }
    Ok(path)
}

/// Load all messages from a Codex rollout file
pub fn load_messages(session_path: &str) -> Result<Vec<ClaudeMessage>, String> {
    let path = Path::new(session_path);
    if !path.exists() {
        return Err(format!("Session file not found: {session_path}"));
    }
    let canonical_path = validate_session_path(path, session_path)?;
    parse_rollout_file(&canonical_path)
}

/// Parse an already-validated Codex rollout JSONL file into messages. Pure of
/// base-path/scheme concerns so providers sharing the identical rollout format
/// (e.g. Open Interpreter) can validate against their own root, call this, and
/// re-tag the provider on the result.
pub(crate) fn parse_rollout_file(canonical_path: &Path) -> Result<Vec<ClaudeMessage>, String> {
    let source = crate::commands::stats::session_files::HistorySnapshot::open(
        canonical_path.to_owned(),
        false,
    )?;
    collect_rollout::<false>(&source).map(|(_, messages)| messages)
}

/// Aggregate-only messages. Preserve row ownership, tool and usage data,
/// without loading display text, images or source evidence into the result.
pub(crate) fn parse_rollout_stats(
    source: &crate::commands::stats::session_files::HistorySnapshot,
) -> Result<(Option<String>, Vec<ClaudeMessage>), String> {
    collect_rollout::<true>(source)
}

fn collect_rollout<const STATS_ONLY: bool>(
    source: &crate::commands::stats::session_files::HistorySnapshot,
) -> Result<(Option<String>, Vec<ClaudeMessage>), String> {
    let mut decoder = decode::Decoder::new(&source.path);
    let mut out = decode::Collector::<STATS_ONLY>::default();
    read_all_rollout_lines(&source.path, &source.file, source.limit(), |slot, bytes| {
        decoder.accept(
            decode::Source {
                slot,
                start: 0,
                bytes,
            },
            &mut out,
        );
    })?;
    if STATS_ONLY
        && out
            .replayed_cwd
            .as_deref()
            .is_some_and(|cwd| cwd != out.cwd.as_deref().unwrap_or("unknown"))
    {
        // Same rejection as cwd_lookup_allows when the summary and the
        // prefix filter disagree. Never transfer a fork to the source cwd.
        return Err("Inconsistent Codex rollout owner".into());
    }
    Ok((out.cwd, out.messages))
}

/// Resolve a single session without enumerating other projects. A missing
/// file (including a watcher deletion) has no reliably attributable project.
pub(crate) fn session_project(session_path: &str) -> Option<(String, String)> {
    let path = validate_session_path(Path::new(session_path), session_path).ok()?;
    if !is_rollout_jsonl(&path) || !path.is_file() {
        return None;
    }
    Some(project_identity(extract_session_cwd(&path).ok()?))
}

fn project_identity(cwd: Option<String>) -> (String, String) {
    let cwd = cwd.unwrap_or_else(|| "unknown".to_string());
    let name = Path::new(&cwd)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| cwd.clone());
    (name, format!("codex://{cwd}"))
}

/// Rename a Codex CLI session by updating its native thread title in
/// `state_5.sqlite`. Codex stores the authoritative, resume-picker-visible
/// name in `threads.title`; the rollout JSONL remains the immutable transcript.
pub fn rename_session_title(
    session_path: &str,
    new_title: &str,
) -> Result<NativeRenameResult, String> {
    let base_path = get_base_path().ok_or_else(|| "Codex not found".to_string())?;
    rename_session_title_from_path(&base_path, session_path, new_title)
}

fn rename_session_title_from_path(
    base_path: &str,
    session_path: &str,
    new_title: &str,
) -> Result<NativeRenameResult, String> {
    let canonical_path = validate_session_path(Path::new(session_path), session_path)?;
    if !is_rollout_jsonl(&canonical_path) {
        return Err(format!("Invalid Codex rollout path: {session_path}"));
    }

    let info = extract_session_info(&canonical_path)?;
    if info.session_id.is_empty() {
        return Err("Codex rollout is missing session metadata id".to_string());
    }

    let conn = open_state_db_read_write(base_path)?;
    let (previous_title, first_user_message): (String, String) = conn
        .query_row(
            "SELECT title, first_user_message FROM threads WHERE id = ?1",
            rusqlite::params![&info.session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| {
            if matches!(e, rusqlite::Error::QueryReturnedNoRows) {
                format!(
                    "Codex thread not found in state database: {}",
                    info.session_id
                )
            } else {
                format!("Failed to read Codex thread metadata: {e}")
            }
        })?;

    let normalized_title = new_title.trim();
    if normalized_title.chars().any(|ch| ch == '\n' || ch == '\r') {
        return Err("Invalid title: Title cannot contain newline characters".to_string());
    }

    let reset_title = if first_user_message.trim().is_empty() {
        info.summary.clone().unwrap_or_default()
    } else {
        first_user_message
    };
    let next_title = if normalized_title.is_empty() {
        reset_title
    } else {
        normalized_title.to_string()
    };

    let affected_rows = conn
        .execute(
            "UPDATE threads SET title = ?1 WHERE id = ?2",
            rusqlite::params![&next_title, &info.session_id],
        )
        .map_err(|e| format!("Failed to rename Codex session: {e}"))?;

    if affected_rows == 0 {
        return Err(format!(
            "Codex thread not found in state database: {}",
            info.session_id
        ));
    }

    Ok(NativeRenameResult {
        success: true,
        previous_title,
        new_title: next_title,
        file_path: session_path.to_string(),
    })
}

/// Best-effort removal of a Codex session's `threads` row from `state_5.sqlite`
/// when the session is deleted, so a native-rename title (see
/// `rename_session_title`) does not linger as an orphaned row after the rollout
/// transcript is gone. Must be called BEFORE the rollout file is trashed — the
/// session id is read from the rollout itself.
///
/// Returns `Ok(())` when there is nothing to clean up (no state database, or no
/// matching row); only a genuine DB/IO failure is an `Err`.
pub fn delete_session_title(session_path: &str) -> Result<(), String> {
    let base_path = get_base_path().ok_or_else(|| "Codex not found".to_string())?;
    let canonical_path = validate_session_path(Path::new(session_path), session_path)?;
    if !is_rollout_jsonl(&canonical_path) {
        return Err(format!("Invalid Codex rollout path: {session_path}"));
    }

    // No state database means there is no native title to clean up.
    if !state_db_path(&base_path).is_file() {
        return Ok(());
    }

    let info = extract_session_info(&canonical_path)?;
    if info.session_id.is_empty() {
        return Ok(());
    }

    let conn = open_state_db_read_write(&base_path)?;
    conn.execute(
        "DELETE FROM threads WHERE id = ?1",
        rusqlite::params![&info.session_id],
    )
    .map_err(|e| format!("Failed to delete Codex thread row: {e}"))?;

    Ok(())
}

// ============================================================================
// Internal helpers
// ============================================================================

const JSON_TYPE_KEY: &[u8] = b"\"type\"";
fn skip_json_ws(bytes: &[u8], mut index: usize) -> usize {
    while bytes
        .get(index)
        .is_some_and(|b| matches!(b, b' ' | b'\n' | b'\r' | b'\t'))
    {
        index += 1;
    }
    index
}

fn has_json_string_field_value(line: &[u8], key: &[u8], value: &[u8]) -> bool {
    let mut search_offset = 0;
    while search_offset < line.len() {
        let Some(relative_pos) = memmem::find(&line[search_offset..], key) else {
            return false;
        };

        let mut index = search_offset + relative_pos + key.len();
        index = skip_json_ws(line, index);
        if line.get(index) != Some(&b':') {
            search_offset = index.min(line.len());
            continue;
        }

        index = skip_json_ws(line, index + 1);
        if line.get(index) != Some(&b'"') {
            search_offset = index.min(line.len());
            continue;
        }

        let value_start = index + 1;
        let value_end = value_start + value.len();
        if line.get(value_start..value_end) == Some(value) && line.get(value_end) == Some(&b'"') {
            return true;
        }

        search_offset = value_end.min(line.len());
    }

    false
}

fn for_each_jsonl_line(data: &[u8], mut visit: impl FnMut(&[u8]) -> bool) {
    let mut start = 0;
    for end in memchr_iter(b'\n', data).chain([data.len()]) {
        if !visit(&data[start..end]) {
            return;
        }
        start = end + 1;
    }
}

fn parse_session_meta_cwd(line: &[u8]) -> Option<String> {
    if !has_json_string_field_value(line, JSON_TYPE_KEY, b"session_meta") {
        return None;
    }

    let mut buf = line.to_vec();
    let val: Value = simd_json::from_slice(&mut buf).ok()?;
    if val.get("type").and_then(|t| t.as_str()) != Some("session_meta") {
        return None;
    }

    val.get("payload")?
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// cwd from a `turn_context` line, the fallback identity source for
/// rollouts that carry no `session_meta` at all (issue #451 follow-up).
fn parse_turn_context_cwd(line: &[u8]) -> Option<String> {
    if !has_json_string_field_value(line, JSON_TYPE_KEY, b"turn_context") {
        return None;
    }

    let mut buf = line.to_vec();
    let val: Value = simd_json::from_slice(&mut buf).ok()?;
    if val.get("type").and_then(|t| t.as_str()) != Some("turn_context") {
        return None;
    }

    val.get("payload")?
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// Session id derived from the rollout filename
/// (`rollout-<timestamp>-<uuid>.jsonl` → `<uuid>`); `None` when the stem
/// doesn't end in a UUID.
pub(crate) fn session_id_from_rollout_filename(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    // For "rollout-….jsonl.zst", file_stem still ends with ".jsonl".
    let stem = stem.strip_suffix(".jsonl").unwrap_or(stem);
    if stem.len() < 36 {
        return None;
    }
    let tail = &stem[stem.len() - 36..];
    let is_uuid = tail.bytes().enumerate().all(|(i, b)| match i {
        8 | 13 | 18 | 23 => b == b'-',
        _ => b.is_ascii_hexdigit(),
    });
    is_uuid.then(|| tail.to_string())
}

fn file_modified_rfc3339(metadata: Option<&fs::Metadata>) -> String {
    metadata
        .and_then(|m| m.modified().ok())
        .map(|t| {
            let dt: DateTime<Utc> = t.into();
            dt.to_rfc3339()
        })
        .unwrap_or_else(|| Utc::now().to_rfc3339())
}

pub(crate) fn extract_session_cwd(rollout_path: &Path) -> Result<Option<String>, String> {
    // Discovery and each sidebar page ask the same question for every
    // rollout. Keep the prefix lookup separate from the full summary:
    // a fork can carry several session_meta records, some without a cwd.
    super::summary_cache::try_read(
        "codex-cwd",
        rollout_path,
        || super::message_source::Version::file(rollout_path),
        || read_session_cwd(rollout_path),
    )
}

fn read_session_cwd(rollout_path: &Path) -> Result<Option<String>, String> {
    #[cfg(test)]
    STREAMED_READS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(rollout_path.to_path_buf());
    let mut cwd = None;
    let mut turn_context_cwd = None;
    visit_rollout_lines(rollout_path, |line| {
        if let Some(found) = parse_session_meta_cwd(line) {
            cwd = Some(found);
            return false;
        }
        // Fallback for rollouts without any session_meta: the LAST
        // turn_context's cwd is where the session actually runs (a fork
        // replays the source's turn contexts first) — issue #451 follow-up.
        if let Some(found) = parse_turn_context_cwd(line) {
            turn_context_cwd = Some(found);
        }
        true
    })?;

    Ok(cwd.or(turn_context_cwd))
}

/// Feed a rollout's lines to `visit` until it returns `false`. A compressed
/// rollout is decompressed only about as far as the lines asked for.
fn visit_rollout_lines(path: &Path, visit: impl FnMut(&[u8]) -> bool) -> Result<(), String> {
    let file = crate::commands::stats::session_files::open_history_file(path)
        .map_err(|e| e.to_string())?;
    visit_open_lines(path, &file, None, visit)
}

#[allow(unsafe_code)]
fn visit_open_lines(
    path: &Path,
    file: &fs::File,
    limit: Option<u64>,
    mut visit: impl FnMut(&[u8]) -> bool,
) -> Result<(), String> {
    if !is_compressed_rollout(path) {
        // SAFETY: read-only mapping of a regular append-only transcript.
        let data = unsafe { Mmap::map(file) }.map_err(|e| e.to_string())?;
        let data = crate::commands::stats::session_files::snapshot_slice(&data, limit)?;
        for_each_jsonl_line(data, visit);
        return Ok(());
    }

    let failed = |e: std::io::Error| format!("Failed to decompress rollout: {e}");
    let bounded = file.take(limit.unwrap_or(u64::MAX));
    let mut reader = BufReader::new(zstd::stream::read::Decoder::new(bounded).map_err(failed)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).map_err(failed)? == 0 {
            return Ok(());
        }
        let content = line.strip_suffix(b"\n").unwrap_or(&line);
        if !visit(content) {
            return Ok(());
        }
    }
}

pub(crate) fn extract_project_scan_info(rollout_path: &Path) -> Result<ProjectScanInfo, String> {
    let cwd = extract_session_cwd(rollout_path)?;
    let metadata = fs::metadata(rollout_path).ok();
    Ok(ProjectScanInfo {
        cwd,
        // Project list scans stay lightweight; session-level message counts
        // are still computed exactly when the project is opened.
        message_count: metadata
            .as_ref()
            .map_or(0, |m| estimate_message_count_from_size(m.len())),
        last_modified: file_modified_rfc3339(metadata.as_ref()),
    })
}

fn state_db_path(base_path: &str) -> PathBuf {
    Path::new(base_path).join(STATE_DB_FILENAME)
}

fn open_state_db(base_path: &str) -> Option<Connection> {
    let db_path = state_db_path(base_path);
    if !db_path.is_file() {
        return None;
    }

    Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()
}

fn open_state_db_read_write(base_path: &str) -> Result<Connection, String> {
    let db_path = state_db_path(base_path);
    if !db_path.is_file() {
        return Err(format!(
            "Codex state database not found: {}",
            db_path.display()
        ));
    }

    Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("Failed to open Codex state database: {e}"))
}

fn load_native_title_index(base_path: &str) -> HashMap<String, String> {
    let Some(conn) = open_state_db(base_path) else {
        return HashMap::new();
    };
    let Ok(mut stmt) = conn.prepare("SELECT id, title, first_user_message FROM threads") else {
        return HashMap::new();
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    }) else {
        return HashMap::new();
    };

    rows.filter_map(std::result::Result::ok)
        .filter_map(|(id, title, first_user_message)| {
            let title = title.trim();
            if title.is_empty() || title == first_user_message.trim() {
                return None;
            }
            Some((id, title.to_string()))
        })
        .collect()
}

pub(crate) fn extract_session_info(rollout_path: &Path) -> Result<SessionInfo, String> {
    super::summary_cache::try_read(
        "codex",
        rollout_path,
        || super::message_source::Version::file(rollout_path),
        || read_session_info(rollout_path),
    )
}

fn read_session_info(rollout_path: &Path) -> Result<SessionInfo, String> {
    let mut session_id = String::new();
    let mut meta_seen = false;
    let mut cwd = None;
    let mut turn_context_cwd = None;
    let mut model = None;
    let mut message_count = 0usize;
    let mut first_time = String::new();
    let mut last_time = String::new();
    let mut has_tool_use = false;
    let mut summary = None;

    let mut buf = Vec::new();
    let file = crate::commands::stats::session_files::open_history_file(rollout_path)
        .map_err(|e| e.to_string())?;
    read_all_rollout_lines(rollout_path, &file, None, |_, line| {
        buf.clear();
        buf.extend_from_slice(line);
        let val: Value = match simd_json::from_slice(&mut buf) {
            Ok(v) => v,
            Err(_) => return,
        };

        let line_type = val.get("type").and_then(|t| t.as_str()).unwrap_or("");

        match line_type {
            // Only the FIRST session_meta identifies the file. `codex fork`
            // replays the source rollout verbatim into the new file, so a
            // forked rollout contains the source's session_meta as history
            // after its own — taking the last one misfiles the session under
            // the source cwd (issue #451).
            "session_meta" if !meta_seen => {
                meta_seen = true;
                if let Some(payload) = val.get("payload") {
                    session_id = payload
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    cwd = payload
                        .get("cwd")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                }
            }
            "turn_context" => {
                if let Some(payload) = val.get("payload") {
                    if model.is_none() {
                        model = payload
                            .get("model")
                            .and_then(|v| v.as_str())
                            .map(String::from);
                    }
                    // Last turn_context wins — the fallback cwd for
                    // rollouts without any session_meta (issue #451).
                    if let Some(tc_cwd) = payload.get("cwd").and_then(|v| v.as_str()) {
                        turn_context_cwd = Some(tc_cwd.to_string());
                    }
                }
            }
            "response_item" => {
                if let Some(payload) = val.get("payload") {
                    let item_type = payload.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    if item_type == "message" {
                        message_count += 1;

                        let ts = payload
                            .get("created_at")
                            .or_else(|| val.get("timestamp"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();

                        if first_time.is_empty() && !ts.is_empty() {
                            first_time.clone_from(&ts);
                        }
                        if !ts.is_empty() {
                            last_time.clone_from(&ts);
                        }

                        // Extract first user message as summary, skipping
                        // auto-injected wrapper blocks (e.g. <environment_context>)
                        // that codex CLI / Codex Desktop prepend to every session —
                        // they are system context, not a real user prompt.
                        if summary.is_none() {
                            if let Some(role) = payload.get("role").and_then(|r| r.as_str()) {
                                if role == "user" {
                                    if let Some(text) = extract_text_from_content(payload) {
                                        if !is_codex_auto_injected_user_text(&text) {
                                            summary = Some(text);
                                        }
                                    }
                                }
                            }
                        }
                    } else if item_type == "local_shell_call"
                        || item_type == "function_call"
                        || item_type == "custom_tool_call"
                        || item_type == "web_search_call"
                    {
                        has_tool_use = true;
                        message_count += 1;
                    } else if item_type == "function_call_output"
                        || item_type == "custom_tool_call_output"
                    {
                        message_count += 1;
                    }
                }
            }
            _ => {}
        }
    })?;

    let last_modified = if last_time.is_empty() {
        file_modified_rfc3339(fs::metadata(rollout_path).ok().as_ref())
    } else {
        last_time.clone()
    };

    // Meta-less rollout fallbacks (issue #451 follow-up): session id from
    // the filename, cwd from the last turn_context.
    if session_id.is_empty() {
        if let Some(id) = session_id_from_rollout_filename(rollout_path) {
            session_id = id;
        }
    }
    if cwd.is_none() {
        cwd = turn_context_cwd;
    }

    Ok(SessionInfo {
        session_id,
        cwd,
        model,
        message_count,
        first_message_time: first_time,
        last_message_time: last_time,
        last_modified,
        file_path: rollout_path.to_string_lossy().to_string(),
        has_tool_use,
        summary,
    })
}

fn extract_text_from_content(item: &Value) -> Option<String> {
    let content = item.get("content")?.as_array()?;
    for c in content {
        let ctype = c.get("type").and_then(|t| t.as_str()).unwrap_or("");
        if ctype == "input_text" || ctype == "output_text" || ctype == "text" {
            if let Some(text) = c.get("text").and_then(|t| t.as_str()) {
                let truncated = match text.char_indices().nth(200) {
                    Some((idx, _)) => format!("{}...", &text[..idx]),
                    None => text.to_string(),
                };
                return Some(truncated);
            }
        }
    }
    None
}

/// Returns true when `text` is an auto-injected wrapper block prepended by
/// codex CLI / Codex Desktop to every session (currently
/// `<environment_context>...</environment_context>`). These look like user
/// messages structurally but contain no real prompt, so they should be
/// skipped when picking a session summary preview.
fn is_codex_auto_injected_user_text(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("<environment_context>")
}

#[cfg(test)]
fn convert_codex_item(
    item: &Value,
    session_id: &str,
    model: Option<&String>,
    line_timestamp: &str,
    counter: &mut u64,
) -> Option<ClaudeMessage> {
    convert_codex_item_with_tool(
        item,
        None,
        session_id,
        model,
        line_timestamp,
        counter,
        decode::Projection::Full,
    )
}

fn message_kind(role: &str) -> &'static str {
    match role {
        "user" => "user",
        "developer" | "system" => "system",
        _ => "assistant",
    }
}

fn convert_codex_item_with_tool(
    item: &Value,
    output_tool: Option<&str>,
    session_id: &str,
    model: Option<&String>,
    line_timestamp: &str,
    counter: &mut u64,
    projection: decode::Projection,
) -> Option<ClaudeMessage> {
    let item_type = item.get("type").and_then(|t| t.as_str())?;
    *counter += 1;

    let uuid = item
        .get("id")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| format!("codex-{counter}"));

    // Ordinary text/image messages never emit tool blocks. A page index
    // needs just identity and role. Find also needs the projected content.
    if matches!(
        projection,
        decode::Projection::Index | decode::Projection::Search
    ) && item_type == "message"
    {
        let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
        return Some(ClaudeMessage {
            uuid,
            message_type: message_kind(role).to_string(),
            content: if projection == decode::Projection::Search {
                convert_codex_content_array(item.get("content"))
            } else {
                None
            },
            ..Default::default()
        });
    }
    let timestamp = item
        .get("created_at")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(line_timestamp)
        .to_string();

    match item_type {
        "message" => {
            let role = item.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            let content = if projection == decode::Projection::Stats {
                None
            } else {
                convert_codex_content_array(item.get("content"))
            };

            // Instructions Codex itself sends to the model (memory guide,
            // multi-agent role, skills, permissions) are not replies: they
            // show as a collapsed system prompt card, as other providers'
            // system prompts do.
            let instructions = matches!(role, "developer" | "system");
            let mut msg = build_codex_message(
                uuid,
                session_id,
                timestamp,
                message_kind(role),
                Some(role),
                content,
                if role == "assistant" {
                    model.cloned()
                } else {
                    None
                },
            );
            if instructions {
                msg.subtype = Some("system_prompt".to_string());
            }
            Some(msg)
        }
        "local_shell_call" => {
            let command = item
                .get("action")
                .and_then(|a| a.get("command"))
                .cloned()
                .unwrap_or(Value::Null);

            let command_str = if let Some(arr) = command.as_array() {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                command.as_str().unwrap_or("").to_string()
            };

            let call_id = item
                .get("call_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            let content = serde_json::json!([{
                "type": "tool_use",
                "id": call_id,
                "name": "Bash",
                "input": { "command": command_str }
            }]);

            Some(build_codex_message(
                uuid,
                session_id,
                timestamp,
                "assistant",
                Some("assistant"),
                Some(content),
                model.cloned(),
            ))
        }
        "function_call" => {
            let raw_name = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let name = map_codex_tool_name(raw_name);
            let call_id = item
                .get("call_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let arguments = item.get("arguments");
            let mut input = parse_tool_arguments(arguments);
            normalize_tool_input(name, &mut input);

            let content = serde_json::json!([{
                "type": "tool_use",
                "id": call_id,
                "name": name,
                "input": input
            }]);

            Some(build_codex_message(
                uuid,
                session_id,
                timestamp,
                "assistant",
                Some("assistant"),
                Some(content),
                model.cloned(),
            ))
        }
        "function_call_output" | "custom_tool_call_output" => {
            // The pairing step still has to distinguish a matched result
            // from an orphan. Analytics never reads the output body.
            let result = if projection == decode::Projection::Stats {
                serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": item.get("call_id").and_then(Value::as_str).unwrap_or("")
                })
            } else {
                codex_tool_result(item, &uuid, session_id, output_tool)
            };
            let content = Value::Array(vec![result]);

            Some(build_codex_message(
                uuid,
                session_id,
                timestamp,
                "user",
                Some("user"),
                Some(content),
                None,
            ))
        }
        "custom_tool_call" => {
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("custom_tool");
            let call_id = item
                .get("call_id")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| uuid.clone());
            let mut input = item.get("input").cloned().unwrap_or(Value::Null);
            normalize_custom_tool_input(name, &mut input);

            let content = serde_json::json!([{
                "type": "tool_use",
                "id": call_id,
                "name": name,
                "input": input
            }]);

            Some(build_codex_message(
                uuid,
                session_id,
                timestamp,
                "assistant",
                Some("assistant"),
                Some(content),
                model.cloned(),
            ))
        }
        "web_search_call" => {
            let search_id = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| uuid.clone());
            let action = item
                .get("action")
                .cloned()
                .unwrap_or_else(|| Value::Object(serde_json::Map::default()));
            let input = normalize_web_search_input(action);

            let content = serde_json::json!([{
                "type": "tool_use",
                "id": search_id,
                "name": "WebSearch",
                "input": input
            }]);

            Some(build_codex_message(
                uuid,
                session_id,
                timestamp,
                "assistant",
                Some("assistant"),
                Some(content),
                model.cloned(),
            ))
        }
        "reasoning" => {
            // Prefer the summary; some backends (e.g. DeepSeek via Codex, #597)
            // leave it empty and store the text as `content[].reasoning_text`.
            let mut thinking_text = join_reasoning_texts(item.get("summary"), |_| true);
            if thinking_text.is_empty() {
                thinking_text = join_reasoning_texts(item.get("content"), |v| {
                    v.get("type").and_then(Value::as_str) == Some("reasoning_text")
                });
            }

            if thinking_text.is_empty() {
                return None;
            }

            let content = serde_json::json!([{
                "type": "thinking",
                "thinking": thinking_text
            }]);

            Some(build_codex_message(
                uuid,
                session_id,
                timestamp,
                "assistant",
                Some("assistant"),
                Some(content),
                model.cloned(),
            ))
        }
        _ => None,
    }
}

/// Joins the `text` of matching entries in a reasoning `summary`/`content` array.
fn join_reasoning_texts(arr: Option<&Value>, keep: impl Fn(&Value) -> bool) -> String {
    arr.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|v| keep(v))
                .filter_map(|v| v.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn convert_codex_event(
    payload: &Value,
    session_id: &str,
    line_timestamp: &str,
    counter: &mut u64,
) -> Option<ClaudeMessage> {
    let event_type = payload.get("type").and_then(|t| t.as_str())?;

    match event_type {
        "task_started" => {
            *counter += 1;
            let mut msg = build_codex_message(
                format!("codex-event-{counter}"),
                session_id,
                line_timestamp.to_string(),
                "progress",
                None,
                None,
                None,
            );
            msg.data = Some(serde_json::json!({
                "type": "waiting_for_task",
                "status": "started",
                "taskId": payload.get("turn_id").and_then(Value::as_str).unwrap_or_default(),
                "message": "Task started"
            }));
            msg.tool_use_id = payload
                .get("turn_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(msg)
        }
        "task_complete" => {
            *counter += 1;
            let mut msg = build_codex_message(
                format!("codex-event-{counter}"),
                session_id,
                line_timestamp.to_string(),
                "progress",
                None,
                None,
                None,
            );
            msg.data = Some(serde_json::json!({
                "type": "waiting_for_task",
                "status": "completed",
                "taskId": payload.get("turn_id").and_then(Value::as_str).unwrap_or_default(),
                "message": "Task completed"
            }));
            msg.tool_use_id = payload
                .get("turn_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(msg)
        }
        "context_compacted" => {
            *counter += 1;
            let mut msg = build_codex_message(
                format!("codex-event-{counter}"),
                session_id,
                line_timestamp.to_string(),
                "system",
                None,
                Some(serde_json::json!("Context compacted")),
                None,
            );
            msg.subtype = Some("microcompact_boundary".to_string());
            msg.level = Some("info".to_string());
            msg.microcompact_metadata = Some(serde_json::json!({
                "trigger": "context_compacted"
            }));
            Some(msg)
        }
        "agent_reasoning" => {
            let text = payload.get("text").and_then(Value::as_str)?.trim();
            if text.is_empty() {
                return None;
            }
            *counter += 1;
            let content = serde_json::json!([{
                "type": "thinking",
                "thinking": text
            }]);
            Some(build_codex_message(
                format!("codex-event-{counter}"),
                session_id,
                line_timestamp.to_string(),
                "assistant",
                Some("assistant"),
                Some(content),
                None,
            ))
        }
        "turn_aborted" => {
            *counter += 1;
            let reason = payload
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let turn_id = payload.get("turn_id").and_then(Value::as_str).unwrap_or("");
            let content = serde_json::json!([{
                "type": "text",
                "text": format!("[Turn Aborted] reason: {reason}, turn: {turn_id}")
            }]);
            let mut msg = build_codex_message(
                format!("codex-abort-{counter}"),
                session_id,
                line_timestamp.to_string(),
                "system",
                None,
                Some(content),
                None,
            );
            msg.subtype = Some("turn_aborted".to_string());
            msg.level = Some("warning".to_string());
            Some(msg)
        }
        // Unsupported/duplicated Codex events are intentionally ignored.
        _ => None,
    }
}

fn convert_codex_compacted(
    payload: &Value,
    session_id: &str,
    line_timestamp: &str,
    counter: &mut u64,
) -> ClaudeMessage {
    *counter += 1;
    let replacement_history_count = payload
        .get("replacement_history")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);

    let mut msg = build_codex_message(
        format!("codex-compacted-{counter}"),
        session_id,
        line_timestamp.to_string(),
        "system",
        None,
        Some(serde_json::json!("Conversation compacted")),
        None,
    );
    msg.subtype = Some("compact_boundary".to_string());
    msg.level = Some("info".to_string());
    msg.compact_metadata = Some(serde_json::json!({
        "trigger": "compacted",
        "replacementHistoryCount": replacement_history_count
    }));
    msg
}

fn extract_token_totals(payload: &Value) -> Option<(u32, u32, u32)> {
    // Recent Codex logs store usage in payload.info.total_token_usage.
    let total = payload.get("info")?.get("total_token_usage")?;
    let input = total.get("input_tokens")?.as_u64()? as u32;
    let output = total.get("output_tokens")?.as_u64()? as u32;
    let cached = total
        .get("cached_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    Some((input, output, cached))
}

fn extract_last_token_usage(payload: &Value) -> Option<(u32, u32, u32)> {
    // Fallback for older/newer variants that only include last token usage.
    let last = payload.get("info")?.get("last_token_usage")?;
    let input = last.get("input_tokens")?.as_u64()? as u32;
    let output = last.get("output_tokens")?.as_u64()? as u32;
    let cached = last
        .get("cached_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    Some((input, output, cached))
}

fn map_codex_tool_name(name: &str) -> &str {
    match name {
        "exec_command" | "shell" | "write_stdin" => "Bash",
        _ => name,
    }
}

fn parse_tool_arguments(arguments: Option<&Value>) -> Value {
    match arguments {
        Some(Value::String(s)) => {
            serde_json::from_str(s).unwrap_or_else(|_| Value::Object(serde_json::Map::default()))
        }
        Some(v) if v.is_object() || v.is_array() => v.clone(),
        _ => Value::Object(serde_json::Map::default()),
    }
}

fn normalize_tool_input(tool_name: &str, input: &mut Value) {
    if tool_name != "Bash" {
        return;
    }

    let Some(obj) = input.as_object_mut() else {
        return;
    };

    // Codex exec_command uses "cmd"; UI Bash renderer expects "command".
    if !obj.contains_key("command") {
        if let Some(cmd) = obj.get("cmd").cloned() {
            match cmd {
                Value::String(_) => {
                    obj.insert("command".to_string(), cmd);
                }
                Value::Array(arr) => {
                    let joined = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ");
                    obj.insert("command".to_string(), Value::String(joined));
                }
                _ => {}
            }
        }
    }

    if let Some(Value::Array(arr)) = obj.get("command").cloned() {
        let joined = arr
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        obj.insert("command".to_string(), Value::String(joined));
    }
}

fn normalize_custom_tool_input(tool_name: &str, input: &mut Value) {
    if input.is_object() {
        return;
    }

    if tool_name == "apply_patch" {
        let patch = input.as_str().unwrap_or("").to_string();
        *input = serde_json::json!({ "patch": patch });
        return;
    }

    *input = serde_json::json!({ "input": input.clone() });
}

fn normalize_web_search_input(action: Value) -> Value {
    let Some(action_obj) = action.as_object() else {
        return Value::Object(serde_json::Map::default());
    };

    let mut input = serde_json::Map::default();
    if let Some(query) = action_obj.get("query").and_then(Value::as_str) {
        input.insert("query".to_string(), Value::String(query.to_string()));
    } else if let Some(url) = action_obj.get("url").and_then(Value::as_str) {
        input.insert("query".to_string(), Value::String(url.to_string()));
    } else if let Some(pattern) = action_obj.get("pattern").and_then(Value::as_str) {
        input.insert("query".to_string(), Value::String(pattern.to_string()));
    }
    if let Some(queries) = action_obj.get("queries").cloned() {
        input.insert("queries".to_string(), queries);
    }
    if let Some(action_type) = action_obj.get("type").and_then(Value::as_str) {
        input.insert(
            "action_type".to_string(),
            Value::String(action_type.to_string()),
        );
    }

    Value::Object(input)
}

/// Preserve the decoded result envelope before either display merge. The
/// provenance identifies the source output item, never the matched call.
fn codex_tool_result(
    item: &Value,
    uuid: &str,
    session_id: &str,
    output_tool: Option<&str>,
) -> Value {
    let output = item.get("output").cloned().unwrap_or(Value::Null);
    let plain_evidence = output.as_str().and_then(|raw| {
        // Each dialect is authenticated by its producing raw tool, not a
        // renderer alias. See evidence::authenticates_header for writer pins.
        // Mismatched/MCP/unknown/orphan outputs still keep their exact raw data.
        if evidence::authenticates_header(raw, output_tool) {
            evidence::plain_output(raw, uuid)
        } else {
            raw.split_once("\nOutput:\n")
                .map(|_| serde_json::json!({"raw":raw,"sourceMessageUuid":uuid}))
        }
    });
    let wrapper = output
        .as_str()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter(|parsed| parsed.get("output").is_some());
    let content = wrapper.as_ref().map_or_else(
        || normalize_tool_output(output),
        |parsed| parsed["output"].clone(),
    );
    let mut result = serde_json::json!({
        "type": "tool_result",
        "tool_use_id": item.get("call_id").and_then(Value::as_str).unwrap_or(""),
        "content": content
    });
    if let Some(plain_evidence) = plain_evidence {
        result["codexOutput"] = plain_evidence;
    }
    if let Some(wrapper) = wrapper {
        result["toolUseResult"] = wrapper;
        result["toolUseResultSource"] = serde_json::json!({
            "messageUuid": uuid, "sessionId": session_id,
            "contentIndex": 0, "association": "single_result"
        });
    }
    result
}

fn normalize_tool_output(output: Value) -> Value {
    let Value::String(raw) = output else {
        return output;
    };

    // exec_command tool output can be a JSON string: {"output":"...", ...}
    if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
        if let Some(inner_output) = parsed.get("output") {
            return inner_output.clone();
        }
    }

    // Codex function wrapper output usually embeds "Output:\n{actual stdout}".
    if let Some((_, out)) = raw.split_once("\nOutput:\n") {
        return Value::String(out.to_string());
    }

    Value::String(raw)
}

fn extract_first_tool_use(content: Option<&Value>) -> Option<Value> {
    let arr = content?.as_array()?;
    arr.iter()
        .find(|item| item.get("type").and_then(Value::as_str) == Some("tool_use"))
        .cloned()
}

fn convert_codex_content_array(content: Option<&Value>) -> Option<Value> {
    let arr = content?.as_array()?;

    let items: Vec<Value> = arr
        .iter()
        .filter_map(|item| {
            let ctype = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
            match ctype {
                "input_text" | "output_text" | "text" => {
                    let text = item.get("text").and_then(|t| t.as_str()).unwrap_or("");
                    Some(serde_json::json!({
                        "type": "text",
                        "text": text
                    }))
                }
                "input_image" => {
                    let image_url = item.get("image_url").and_then(Value::as_str).unwrap_or("");
                    if image_url.is_empty() {
                        return None;
                    }
                    Some(serde_json::json!({
                        "type": "image",
                        "source": {
                            "type": "url",
                            "url": image_url
                        }
                    }))
                }
                "refusal" => {
                    let refusal = item
                        .get("refusal")
                        .and_then(|t| t.as_str())
                        .unwrap_or("Refused");
                    Some(serde_json::json!({
                        "type": "text",
                        "text": format!("[Refusal] {refusal}")
                    }))
                }
                _ => None,
            }
        })
        .collect();

    if items.is_empty() {
        None
    } else {
        Some(Value::Array(items))
    }
}

fn build_codex_message(
    uuid: String,
    session_id: &str,
    timestamp: String,
    message_type: &str,
    role: Option<&str>,
    content: Option<Value>,
    model: Option<String>,
) -> ClaudeMessage {
    let tool_use = if message_type == "assistant" {
        extract_first_tool_use(content.as_ref())
    } else {
        None
    };

    let mut msg = build_provider_message(
        "codex",
        uuid,
        session_id,
        timestamp,
        message_type,
        role,
        content,
        model,
    );
    msg.tool_use = tool_use;
    msg
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use serial_test::serial;
    use std::ffi::OsString;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn codex_plain_exit_header_preserves_source_evidence() {
        for (tool, header, code) in [
            (
                "exec_command",
                "Wall time: 0.1000 seconds\nProcess exited with code 0",
                0,
            ),
            (
                "write_stdin",
                "Chunk ID: abc\nWall time: 0.1000 seconds\nProcess exited with code 2",
                2,
            ),
            ("apply_patch", "Exit code: 0\nWall time: 0.1 seconds", 0),
            ("shell_command", "Exit code: -1\nWall time: 0 seconds", -1),
        ] {
            let raw = format!("{header}\nOutput:\nError: ordinary stdout\nExit code: 7\nProcess exited with code 8\nOutput:\nExit code: 9");
            let result = codex_tool_result(
                &json!({"type":"function_call_output","call_id":"same","output":raw}),
                "result-source",
                "session",
                Some(tool),
            );
            assert_eq!(result["codexOutput"]["exitCode"], code);
            assert_eq!(result["codexOutput"]["raw"], raw);
            assert_eq!(result["codexOutput"]["sourceMessageUuid"], "result-source");
            assert_eq!(result["content"], raw.split_once("\nOutput:\n").unwrap().1);
        }
    }

    #[test]
    fn codex_mismatched_headers_keep_raw_without_exit() {
        for tool in [
            Some("exec_command"),
            Some("write_stdin"),
            Some("apply_patch"),
            Some("shell_command"),
            Some("shell"),
            Some("local_shell"),
            Some("container.exec"),
            Some("mcp__srv__run"),
            Some("unknown"),
            Some("Bash"),
            None,
        ] {
            for (label, supported) in [
                (
                    "Process exited with code 2",
                    matches!(tool, Some("exec_command" | "write_stdin")),
                ),
                (
                    "Exit code: 2",
                    matches!(tool, Some("apply_patch" | "shell_command")),
                ),
            ] {
                if supported {
                    continue;
                }
                let raw = format!("Wall time: 0 seconds\n{label}\nOutput:\nsynthetic stdout");
                let result = codex_tool_result(
                    &json!({"type":"function_call_output","call_id":"same","output":raw}),
                    "result-source",
                    "session",
                    tool,
                );
                assert_eq!(
                    result["codexOutput"],
                    json!({"raw":raw,"sourceMessageUuid":"result-source"}),
                    "{tool:?}: {label}"
                );
            }
        }
    }

    struct EnvVarGuard {
        key: &'static str,
        original: Option<OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &std::path::Path) -> Self {
            let original = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, original }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            if let Some(value) = self.original.as_ref() {
                std::env::set_var(self.key, value);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }

    fn write_codex_rollout(
        sessions_dir: &Path,
        filename: &str,
        session_id: &str,
        cwd: &str,
        first_prompt: &str,
    ) -> PathBuf {
        let rollout_path = sessions_dir.join(filename);
        let lines = [
            json!({
                "type": "session_meta",
                "payload": { "id": session_id, "cwd": cwd }
            }),
            json!({
                "timestamp": "2026-02-21T10:00:00Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "created_at": "2026-02-21T10:00:00Z",
                    "content": [{ "type": "input_text", "text": first_prompt }]
                }
            }),
        ];
        let content = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{content}\n"))
            .expect("rollout fixture should be written");
        rollout_path
    }

    #[test]
    fn project_scan_groups_active_and_archived_prefixes_and_reports_only_unread_rollouts() {
        let root = tempfile::tempdir().unwrap();
        let active = root.path().join("sessions/2026/03");
        let archived = root.path().join("archived_sessions");
        fs::create_dir_all(&active).unwrap();
        fs::create_dir_all(&archived).unwrap();
        let prefix = |cwd| session_meta_line_with("2026-03-04T00:00:00Z", "sess", cwd).to_string();
        fs::write(active.join("rollout-a.jsonl"), prefix("/a")).unwrap();
        fs::write(active.join("rollout-a.jsonl.zst"), "shadowed").unwrap();
        fs::write(archived.join("rollout-b.jsonl"), prefix("/a")).unwrap();
        let bytes = zstd::encode_all(prefix("/b").as_bytes(), 1).unwrap();
        write_compressed_rollout(&archived, &bytes);
        let broken = archived.join("rollout-broken.jsonl.zst");
        fs::write(&broken, "bad zstd").unwrap();
        let report = ScanReport::default();
        let projects =
            scan_projects_from_path_reporting(root.path().to_str().unwrap(), &report).unwrap();
        let mut counts: Vec<_> = projects
            .iter()
            .map(|p| (p.actual_path.as_str(), p.session_count))
            .collect();
        counts.sort_unstable();
        assert_eq!(counts, [("/a", 2), ("/b", 1)]);
        let unread = report.into_unread();
        assert_eq!(unread.len(), 1);
        assert!(unread[0].contains("rollout-broken.jsonl.zst"));
        assert!(!FULL_READS
            .lock()
            .unwrap()
            .iter()
            .any(|path| path.starts_with(root.path())));
    }

    #[test]
    #[serial]
    fn a_project_scan_and_repeated_pages_share_one_cwd_read_per_rollout_version() {
        let root = tempfile::tempdir().unwrap();
        let _env = EnvVarGuard::set("CODEX_HOME", root.path());
        let dir = root.path().join("sessions");
        fs::create_dir_all(&dir).unwrap();
        for suffix in ["jsonl", "jsonl.zst"] {
            let file = dir.join(format!("rollout-cache-{suffix}.{suffix}"));
            let write = |name: &str| {
                let body = format!(
                    "{}\n",
                    json!({
                        "type":"session_meta",
                        "payload": { "id":"session", "cwd":name }
                    })
                );
                let data = if suffix == "jsonl" {
                    body.into_bytes()
                } else {
                    zstd::stream::encode_all(body.as_bytes(), 1).unwrap()
                };
                fs::write(&file, data).unwrap();
            };
            let reads = || {
                STREAMED_READS
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|p| *p == &file)
                    .count()
            };
            write("/work/a");
            let old = file.metadata().unwrap().modified().unwrap();
            assert_eq!(
                extract_project_scan_info(&file).unwrap().cwd.as_deref(),
                Some("/work/a")
            );
            for _ in 0..3 {
                assert!(cwd_lookup_allows(&file, "/work/a"));
                assert!(!cwd_lookup_allows(&file, "/work/b"));
            }
            assert_eq!(reads(), 1);
            // Replacement can preserve both the visible name and mtime.
            fs::rename(&file, file.with_extension("old")).unwrap();
            write("/work/b");
            fs::OpenOptions::new()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(old)
                .unwrap();
            assert!(!cwd_lookup_allows(&file, "/work/a"));
            assert!(cwd_lookup_allows(&file, "/work/b"));
            assert_eq!(reads(), 2);
            fs::remove_file(&file).unwrap();
            assert!(extract_session_cwd(&file).is_err());
        }
    }

    #[test]
    #[serial]
    fn watcher_routes_active_and_compressed_archived_sessions_without_probing_during_startup() {
        use crate::commands::watcher::{prime_watch_signatures, to_file_watch_event};
        use notify_debouncer_mini::{DebouncedEvent, DebouncedEventKind};
        let home = crate::test_utils::SandboxHome::new();
        let root = home.path().join(".codex");
        let _env = EnvVarGuard::set("CODEX_HOME", &root);
        let meta = r#"{"type":"session_meta","payload":{"id":"s","cwd":"/work/actual"}}"#;
        for (folder, suffix) in [("sessions", ".jsonl"), ("archived_sessions", ".jsonl.zst")] {
            let dir = root.join(folder);
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("rollout-watch{suffix}"));
            fs::write(&path, "").unwrap();
            prime_watch_signatures(&dir);
            let event = DebouncedEvent {
                path: path.clone(),
                kind: DebouncedEventKind::Any,
            };
            assert!(to_file_watch_event(&event).is_none());
            assert!(!STREAMED_READS
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.ends_with(path.file_name().unwrap())));
            let bytes = if folder == "sessions" {
                meta.as_bytes().to_vec()
            } else {
                zstd::encode_all(meta.as_bytes(), 1).unwrap()
            };
            fs::write(&path, bytes).unwrap();
            let actual = to_file_watch_event(&event).unwrap();
            assert_eq!(actual.project_path, "codex:///work/actual");
            assert_eq!(actual.session_path, path.to_string_lossy());
            assert!(to_file_watch_event(&event).is_none());
            fs::remove_file(&path).unwrap();
            assert_eq!(
                to_file_watch_event(&event).unwrap().project_path,
                "codex://*"
            );
        }
    }

    fn create_codex_state_db(codex_home: &Path, rows: &[(&str, &str, &str)]) {
        let conn = Connection::open(codex_home.join(STATE_DB_FILENAME))
            .expect("codex state db should be created");
        conn.execute(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                first_user_message TEXT NOT NULL
            )",
            [],
        )
        .expect("threads table should be created");

        for (id, title, first_user_message) in rows {
            conn.execute(
                "INSERT INTO threads (id, title, first_user_message) VALUES (?1, ?2, ?3)",
                rusqlite::params![id, title, first_user_message],
            )
            .expect("thread row should be inserted");
        }
    }

    #[test]
    fn map_exec_command_to_bash() {
        assert_eq!(map_codex_tool_name("exec_command"), "Bash");
        assert_eq!(map_codex_tool_name("shell"), "Bash");
        assert_eq!(map_codex_tool_name("write_stdin"), "Bash");
        assert_eq!(map_codex_tool_name("batch_execute"), "batch_execute");
    }

    #[test]
    fn normalize_bash_input_maps_cmd_to_command() {
        let mut input = json!({ "cmd": "pwd && ls -la" });
        normalize_tool_input("Bash", &mut input);
        assert_eq!(
            input.get("command").and_then(Value::as_str),
            Some("pwd && ls -la")
        );
    }

    #[test]
    fn normalize_bash_input_maps_command_array_to_string() {
        let mut input = json!({ "command": ["bash", "-lc", "pwd"] });
        normalize_tool_input("Bash", &mut input);
        assert_eq!(
            input.get("command").and_then(Value::as_str),
            Some("bash -lc pwd")
        );
    }

    #[test]
    fn normalize_tool_output_extracts_wrapped_output() {
        let wrapped = "Chunk ID: abc\nWall time: 0.01 seconds\nOutput:\nhello\nworld";
        let out = normalize_tool_output(Value::String(wrapped.to_string()));
        assert_eq!(out.as_str(), Some("hello\nworld"));
    }

    #[test]
    fn normalize_tool_output_extracts_json_output_field() {
        let out = normalize_tool_output(Value::String(
            r#"{"output":"done","metadata":{"exit_code":0}}"#.to_string(),
        ));
        assert_eq!(out.as_str(), Some("done"));
    }

    #[test]
    fn parse_nested_token_count_totals() {
        let payload = json!({
            "type": "token_count",
            "info": {
                "total_token_usage": {
                    "input_tokens": 120,
                    "output_tokens": 30
                }
            }
        });
        assert_eq!(extract_token_totals(&payload), Some((120, 30, 0)));
    }

    #[test]
    fn normalize_custom_tool_input_wraps_apply_patch_text() {
        let mut input = Value::String("*** Begin Patch".to_string());
        normalize_custom_tool_input("apply_patch", &mut input);
        assert_eq!(
            input.get("patch").and_then(Value::as_str),
            Some("*** Begin Patch")
        );
    }

    #[test]
    fn normalize_web_search_input_extracts_query_and_type() {
        let input = normalize_web_search_input(json!({
            "type": "search",
            "query": "codex parser",
            "queries": ["codex parser", "codex rollout"]
        }));
        assert_eq!(
            input.get("query").and_then(Value::as_str),
            Some("codex parser")
        );
        assert_eq!(
            input.get("action_type").and_then(Value::as_str),
            Some("search")
        );
        assert!(input.get("queries").is_some());
    }

    #[test]
    fn convert_content_array_maps_input_image_to_image() {
        let converted = convert_codex_content_array(Some(&json!([
            {
                "type": "input_image",
                "image_url": "data:image/png;base64,abc"
            }
        ])))
        .expect("content should be converted");

        let arr = converted
            .as_array()
            .expect("converted content should be an array");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0].get("type").and_then(Value::as_str), Some("image"));
        assert_eq!(
            arr[0]
                .get("source")
                .and_then(|v| v.get("url"))
                .and_then(Value::as_str),
            Some("data:image/png;base64,abc")
        );
    }

    fn reasoning_thinking_text(item: &Value) -> Option<String> {
        let mut counter = 0u64;
        let msg = convert_codex_item(
            item,
            "session-1",
            None,
            "2026-09-21T10:34:53Z",
            &mut counter,
        )?;
        assert_eq!(msg.message_type, "assistant");
        let arr = msg.content.as_ref().and_then(Value::as_array)?;
        assert_eq!(arr[0].get("type").and_then(Value::as_str), Some("thinking"));
        arr[0]
            .get("thinking")
            .and_then(Value::as_str)
            .map(String::from)
    }

    #[test]
    fn convert_reasoning_item_falls_back_to_content_reasoning_text() {
        // DeepSeek via Codex leaves `summary` empty and stores the text in
        // `content[]` as `reasoning_text` entries (#597).
        let text = reasoning_thinking_text(&json!({
            "type": "reasoning",
            "summary": [],
            "content": [{ "type": "reasoning_text", "text": "Let me generate it." }],
            "encrypted_content": "opaque"
        }));

        assert_eq!(text.as_deref(), Some("Let me generate it."));
    }

    #[test]
    fn convert_reasoning_item_prefers_summary_over_content() {
        let text = reasoning_thinking_text(&json!({
            "type": "reasoning",
            "summary": [{ "type": "summary_text", "text": "Summary" }],
            "content": [{ "type": "reasoning_text", "text": "Raw" }]
        }));

        assert_eq!(text.as_deref(), Some("Summary"));
    }

    #[test]
    fn convert_custom_tool_call_to_tool_use() {
        let mut counter = 0u64;
        let msg = convert_codex_item(
            &json!({
                "type": "custom_tool_call",
                "name": "apply_patch",
                "call_id": "call_patch_1",
                "input": "*** Begin Patch"
            }),
            "session-1",
            None,
            "2026-02-19T12:00:00Z",
            &mut counter,
        )
        .expect("custom_tool_call should be converted");

        assert_eq!(msg.message_type, "assistant");
        let arr = msg
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("content should be an array");
        assert_eq!(arr[0].get("type").and_then(Value::as_str), Some("tool_use"));
        assert_eq!(
            arr[0].get("name").and_then(Value::as_str),
            Some("apply_patch")
        );
        assert_eq!(
            arr[0]
                .get("input")
                .and_then(|v| v.get("patch"))
                .and_then(Value::as_str),
            Some("*** Begin Patch")
        );
    }

    #[test]
    fn convert_parallel_agent_function_calls_preserves_protocol_fields() {
        let fixtures = [
            (
                json!({
                    "type": "function_call",
                    "name": "spawn_agent",
                    "call_id": "call_spawn_1",
                    "arguments": "{\"message\":\"Check the API\"}"
                }),
                "spawn_agent",
            ),
            (
                json!({
                    "type": "function_call",
                    "name": "wait_agent",
                    "call_id": "call_wait_1",
                    "arguments": "{\"targets\":[\"agent-1\",\"agent-2\"]}"
                }),
                "wait_agent",
            ),
        ];
        let mut counter = 0u64;

        for (item, expected_name) in fixtures {
            let msg = convert_codex_item(
                &item,
                "session-1",
                None,
                "2026-07-07T00:00:00Z",
                &mut counter,
            )
            .expect("collaboration function call should be converted");
            let block = msg
                .content
                .as_ref()
                .and_then(Value::as_array)
                .and_then(|blocks| blocks.first())
                .expect("tool use block should exist");

            assert_eq!(block["type"], "tool_use");
            assert_eq!(block["name"], expected_name);
            assert!(block["input"].is_object());
        }
    }

    #[test]
    fn convert_custom_tool_call_output_to_tool_result() {
        let mut counter = 0u64;
        let msg = convert_codex_item(
            &json!({
                "type": "custom_tool_call_output",
                "call_id": "call_patch_1",
                "output": "{\"output\":\"Success. Updated files\",\"metadata\":{\"exit_code\":0}}"
            }),
            "session-1",
            None,
            "2026-02-19T12:00:01Z",
            &mut counter,
        )
        .expect("custom_tool_call_output should be converted");

        assert_eq!(msg.message_type, "user");
        let arr = msg
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("content should be an array");
        assert_eq!(
            arr[0].get("type").and_then(Value::as_str),
            Some("tool_result")
        );
        assert_eq!(
            arr[0].get("tool_use_id").and_then(Value::as_str),
            Some("call_patch_1")
        );
        assert_eq!(
            arr[0].get("content").and_then(Value::as_str),
            Some("Success. Updated files")
        );
    }

    #[test]
    fn convert_web_search_call_to_web_search_tool_use() {
        let mut counter = 0u64;
        let msg = convert_codex_item(
            &json!({
                "type": "web_search_call",
                "action": {
                    "type": "open_page",
                    "url": "https://example.com"
                }
            }),
            "session-1",
            None,
            "2026-02-19T12:00:02Z",
            &mut counter,
        )
        .expect("web_search_call should be converted");

        assert_eq!(msg.message_type, "assistant");
        let arr = msg
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("content should be an array");
        assert_eq!(arr[0].get("type").and_then(Value::as_str), Some("tool_use"));
        assert_eq!(
            arr[0].get("name").and_then(Value::as_str),
            Some("WebSearch")
        );
        assert_eq!(
            arr[0]
                .get("input")
                .and_then(|v| v.get("query"))
                .and_then(Value::as_str),
            Some("https://example.com")
        );
    }

    #[test]
    fn merge_tool_result_into_previous_tool_use_message() {
        let mut messages = [build_codex_message(
            "assistant-1".to_string(),
            "session-1",
            "2026-02-19T12:00:00Z".to_string(),
            "assistant",
            Some("assistant"),
            Some(json!([{
                "type": "tool_use",
                "id": "call_abc",
                "name": "Bash",
                "input": { "command": "pwd" }
            }])),
            None,
        )];

        let mut result_msg = build_codex_message(
            "user-1".to_string(),
            "session-1",
            "2026-02-19T12:00:01Z".to_string(),
            "user",
            Some("user"),
            Some(json!([{
                "type": "tool_result",
                "tool_use_id": "call_abc",
                "content": "ok"
            }])),
            None,
        );

        let mut owners = crate::models::tool_results::ToolOwners::default();
        assert!(owners.remember(&messages[0], 0));
        assert!(owners.move_results(&mut result_msg, |i, block| {
            crate::models::tool_results::append_content_block(&mut messages[i], block);
        }));
        let merged_arr = messages[0]
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("assistant message content should be an array");
        assert_eq!(merged_arr.len(), 2);
        assert_eq!(
            merged_arr[1].get("type").and_then(Value::as_str),
            Some("tool_result")
        );
    }

    #[test]
    fn build_codex_message_sets_tool_use_from_content() {
        let msg = build_codex_message(
            "assistant-1".to_string(),
            "session-1",
            "2026-02-19T12:00:00Z".to_string(),
            "assistant",
            Some("assistant"),
            Some(json!([{
                "type": "tool_use",
                "id": "call_1",
                "name": "Bash",
                "input": {"command": "pwd"}
            }])),
            None,
        );

        assert!(msg.tool_use.is_some());
        assert_eq!(
            msg.tool_use
                .as_ref()
                .and_then(|v| v.get("name"))
                .and_then(Value::as_str),
            Some("Bash")
        );
    }

    #[test]
    fn convert_task_started_event_to_progress_message() {
        let mut counter = 0u64;
        let msg = convert_codex_event(
            &json!({
                "type": "task_started",
                "turn_id": "turn_1"
            }),
            "session-1",
            "2026-02-19T12:00:00Z",
            &mut counter,
        )
        .expect("task_started should be converted");

        assert_eq!(msg.message_type, "progress");
        assert_eq!(
            msg.data
                .as_ref()
                .and_then(|v| v.get("status"))
                .and_then(Value::as_str),
            Some("started")
        );
    }

    #[test]
    fn convert_context_compacted_event_to_system_message() {
        let mut counter = 0u64;
        let msg = convert_codex_event(
            &json!({
                "type": "context_compacted"
            }),
            "session-1",
            "2026-02-19T12:00:00Z",
            &mut counter,
        )
        .expect("context_compacted should be converted");

        assert_eq!(msg.message_type, "system");
        assert_eq!(msg.subtype.as_deref(), Some("microcompact_boundary"));
    }

    #[test]
    fn convert_agent_reasoning_event_to_thinking_message() {
        let mut counter = 0u64;
        let msg = convert_codex_event(
            &json!({
                "type": "agent_reasoning",
                "text": "**Inspecting parsers**"
            }),
            "session-1",
            "2026-02-19T12:00:00Z",
            &mut counter,
        )
        .expect("agent_reasoning should be converted");

        assert_eq!(msg.message_type, "assistant");
        let arr = msg
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("content should be an array");
        assert_eq!(arr[0].get("type").and_then(Value::as_str), Some("thinking"));
        assert_eq!(
            arr[0].get("thinking").and_then(Value::as_str),
            Some("**Inspecting parsers**")
        );
    }

    #[test]
    fn convert_agent_reasoning_event_skips_empty_text() {
        let mut counter = 0u64;
        let msg = convert_codex_event(
            &json!({
                "type": "agent_reasoning",
                "text": "   "
            }),
            "session-1",
            "2026-02-19T12:00:00Z",
            &mut counter,
        );

        assert!(msg.is_none());
        assert_eq!(counter, 0);
    }

    #[test]
    fn convert_agent_message_event_not_handled() {
        // agent_message events are skipped in load_messages() to avoid
        // duplicating response_item messages. convert_codex_event should
        // return None for them.
        let mut counter = 0u64;
        let msg = convert_codex_event(
            &json!({
                "type": "agent_message",
                "message": "Working on requested changes"
            }),
            "session-1",
            "2026-02-19T12:00:00Z",
            &mut counter,
        );
        assert!(msg.is_none());
    }

    #[test]
    fn convert_user_message_event_not_handled() {
        // user_message events are skipped in load_messages() to avoid
        // duplicating response_item messages. convert_codex_event should
        // return None for them.
        let mut counter = 0u64;
        let msg = convert_codex_event(
            &json!({
                "type": "user_message",
                "message": "Please patch this file"
            }),
            "session-1",
            "2026-02-19T12:00:00Z",
            &mut counter,
        );
        assert!(msg.is_none());
    }

    #[test]
    fn convert_compacted_line_to_system_message() {
        let mut counter = 0u64;
        let msg = convert_codex_compacted(
            &json!({
                "message": "",
                "replacement_history": [{"type":"message"}]
            }),
            "session-1",
            "2026-02-19T12:00:00Z",
            &mut counter,
        );

        assert_eq!(msg.message_type, "system");
        assert_eq!(msg.subtype.as_deref(), Some("compact_boundary"));
        assert_eq!(
            msg.compact_metadata
                .as_ref()
                .and_then(|v| v.get("replacementHistoryCount"))
                .and_then(Value::as_u64),
            Some(1)
        );
    }

    #[test]
    #[serial]
    fn window_validates_before_reuse_and_rebuilds_on_append_and_replacement() {
        let root = TempDir::new().unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", root.path());
        let dir = root.path().join("sessions");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("rollout-test.jsonl");
        let row = json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}).to_string();
        fs::write(&path, &row).unwrap();
        let path = path.canonicalize().unwrap();
        let raw = path.to_str().unwrap();
        let reads = || {
            FULL_READS
                .lock()
                .unwrap()
                .iter()
                .filter(|p| **p == path)
                .count()
        };
        let waiting = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    waiting.wait();
                    assert_eq!(window::page(raw, 0, 1).unwrap().total_count, 1);
                });
            }
        });
        let first = window::page(raw, 0, 1).unwrap();
        let uuid = first.messages[0].uuid.clone();
        assert_eq!(window::offset(raw, &uuid).unwrap(), Some(0));
        assert_eq!(window::offset(raw, "missing").unwrap(), None);
        assert_eq!(window::page(raw, 1, 1).unwrap().total_count, 1);
        assert_eq!(reads(), 1);

        fs::write(&path, format!("{row}\n{row}")).unwrap();
        assert_eq!(window::offset(raw, &uuid).unwrap(), Some(1));
        assert_eq!(reads(), 2);
        let replacement = dir.join("other");
        fs::write(&replacement, format!("{}\n{row}", row.replace("hi", "ok"))).unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert!(window::page(raw, 1, 1).unwrap().messages[0]
            .content
            .as_ref()
            .unwrap()
            .to_string()
            .contains("ok"));
        assert_eq!(reads(), 3);
        fs::remove_file(&path).unwrap();
        assert!(window::page(raw, 0, 1).is_err());
        assert!(window::offset(raw, &uuid).is_err());
        let outside = root.path().join("rollout-test.jsonl");
        fs::write(&outside, row).unwrap();
        assert!(window::page(outside.to_str().unwrap(), 0, 1).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside, &path).unwrap();
            assert!(window::page(raw, 0, 1).is_err());
        }

        let invalid = dir.join("rollout-corrupt.jsonl.zst");
        fs::write(&invalid, b"not zstandard").unwrap();
        assert!(window::page(invalid.to_str().unwrap(), 0, 1).is_err());
    }

    #[test]
    #[serial]
    fn load_messages_parses_codex_rollout_end_to_end() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout_path = sessions_dir.join("rollout-2026-02-19.jsonl");

        let lines = vec![
            json!({
                "timestamp": "2026-02-19T12:00:00Z",
                "type": "session_meta",
                "payload": { "id": "sess-1" }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:01Z",
                "type": "turn_context",
                "payload": { "model": "gpt-5-codex" }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:02Z",
                "type": "response_item",
                "payload": {
                    "id": "item-1",
                    "type": "function_call",
                    "name": "exec_command",
                    "call_id": "call_1",
                    "arguments": "{\"cmd\":\"pwd\"}"
                }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:03Z",
                "type": "response_item",
                "payload": {
                    "id": "item-2",
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": "{\"output\":\"/tmp\",\"metadata\":{\"exit_code\":0}}"
                }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:04Z",
                "type": "response_item",
                "payload": {
                    "id": "item-3",
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "done" }]
                }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:05Z",
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": {
                            "input_tokens": 100,
                            "output_tokens": 20
                        }
                    }
                }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:06Z",
                "type": "event_msg",
                "payload": {
                    "type": "task_started",
                    "turn_id": "turn_1"
                }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:07Z",
                "type": "event_msg",
                "payload": {
                    "type": "task_complete",
                    "turn_id": "turn_1"
                }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:08Z",
                "type": "event_msg",
                "payload": {
                    "type": "context_compacted"
                }
            }),
            json!({
                "timestamp": "2026-02-19T12:00:09Z",
                "type": "compacted",
                "payload": {
                    "replacement_history": [{ "type": "message" }, { "type": "summary" }]
                }
            }),
        ];

        let content = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{content}\n")).expect("fixture should be written");

        let messages = load_messages(
            rollout_path
                .to_str()
                .expect("rollout path should be valid UTF-8"),
        )
        .expect("rollout should be parsed");

        assert_eq!(messages.len(), 6);
        assert_eq!(messages[0].message_type, "assistant");
        assert_eq!(messages[1].message_type, "assistant");
        assert_eq!(messages[2].message_type, "progress");
        assert_eq!(messages[3].message_type, "progress");
        assert_eq!(messages[4].message_type, "system");
        assert_eq!(messages[5].message_type, "system");

        let first_blocks = messages[0]
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("first message content should be an array");
        assert_eq!(first_blocks.len(), 2);
        assert_eq!(
            first_blocks[0].get("type").and_then(Value::as_str),
            Some("tool_use")
        );
        assert_eq!(
            first_blocks[1].get("type").and_then(Value::as_str),
            Some("tool_result")
        );
        assert_eq!(
            first_blocks[1].get("content").and_then(Value::as_str),
            Some("/tmp")
        );

        assert_eq!(
            messages[0]
                .tool_use
                .as_ref()
                .and_then(|v| v.get("name"))
                .and_then(Value::as_str),
            Some("Bash")
        );
        assert_eq!(messages[0].model.as_deref(), Some("gpt-5-codex"));
        assert_eq!(messages[1].model.as_deref(), Some("gpt-5-codex"));

        assert_eq!(
            messages[1].usage.as_ref().and_then(|u| u.input_tokens),
            Some(100)
        );
        assert_eq!(
            messages[1].usage.as_ref().and_then(|u| u.output_tokens),
            Some(20)
        );

        assert_eq!(
            messages[2]
                .data
                .as_ref()
                .and_then(|v| v.get("status"))
                .and_then(Value::as_str),
            Some("started")
        );
        assert_eq!(
            messages[3]
                .data
                .as_ref()
                .and_then(|v| v.get("status"))
                .and_then(Value::as_str),
            Some("completed")
        );
        assert_eq!(
            messages[4].subtype.as_deref(),
            Some("microcompact_boundary")
        );
        assert_eq!(messages[5].subtype.as_deref(), Some("compact_boundary"));
        assert_eq!(
            messages[5]
                .compact_metadata
                .as_ref()
                .and_then(|v| v.get("replacementHistoryCount"))
                .and_then(Value::as_u64),
            Some(2)
        );

        assert!(messages
            .iter()
            .all(|m| m.provider.as_deref() == Some("codex")));
        assert!(messages.iter().all(|m| m.session_id == "sess-1"));
    }

    #[test]
    #[serial]
    fn load_messages_skips_duplicate_event_msg_for_user_and_agent() {
        // Codex logs user/assistant text in both response_item (type=message)
        // and event_msg (type=user_message / agent_message). Only the
        // response_item version should be kept.
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout_path = sessions_dir.join("rollout-dedup-test.jsonl");

        let lines = [
            json!({
                "timestamp": "2026-03-01T10:00:00Z",
                "type": "session_meta",
                "payload": { "id": "sess-dedup" }
            }),
            // User message via response_item (canonical)
            json!({
                "timestamp": "2026-03-01T10:00:01Z",
                "type": "response_item",
                "payload": {
                    "id": "item-u1",
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "hello" }]
                }
            }),
            // Duplicate user message via event_msg (should be skipped)
            json!({
                "timestamp": "2026-03-01T10:00:01Z",
                "type": "event_msg",
                "payload": {
                    "type": "user_message",
                    "message": "hello"
                }
            }),
            // Assistant message via response_item (canonical)
            json!({
                "timestamp": "2026-03-01T10:00:02Z",
                "type": "response_item",
                "payload": {
                    "id": "item-a1",
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "hi there" }]
                }
            }),
            // Duplicate assistant message via event_msg (should be skipped)
            json!({
                "timestamp": "2026-03-01T10:00:02Z",
                "type": "event_msg",
                "payload": {
                    "type": "agent_message",
                    "message": "hi there"
                }
            }),
            // Non-duplicate event (token_count) should still be processed
            json!({
                "timestamp": "2026-03-01T10:00:03Z",
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": {
                            "input_tokens": 50,
                            "output_tokens": 10
                        }
                    }
                }
            }),
        ];

        let content = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{content}\n")).expect("fixture should be written");

        let messages = load_messages(
            rollout_path
                .to_str()
                .expect("rollout path should be valid UTF-8"),
        )
        .expect("rollout should be parsed");

        // Only 2 messages: 1 user + 1 assistant (no duplicates from event_msg)
        // Before this fix, there were 4 messages (each duplicated by event_msg).
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].message_type, "user");
        assert_eq!(messages[1].message_type, "assistant");

        // Verify content is correct
        let user_text = messages[0]
            .content
            .as_ref()
            .and_then(Value::as_array)
            .and_then(|arr| arr[0].get("text"))
            .and_then(Value::as_str);
        assert_eq!(user_text, Some("hello"));

        let assistant_text = messages[1]
            .content
            .as_ref()
            .and_then(Value::as_array)
            .and_then(|arr| arr[0].get("text"))
            .and_then(Value::as_str);
        assert_eq!(assistant_text, Some("hi there"));

        // token_count event should still be applied to assistant message
        assert_eq!(
            messages[1].usage.as_ref().and_then(|u| u.input_tokens),
            Some(50)
        );
    }

    #[test]
    #[serial]
    fn load_messages_dedup_multi_turn_conversation() {
        // Simulates a realistic multi-turn Codex conversation where each
        // user/assistant message appears as both response_item and event_msg.
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout_path = sessions_dir.join("rollout-multiturn.jsonl");

        let lines = [
            json!({
                "timestamp": "2026-03-01T10:00:00Z",
                "type": "session_meta",
                "payload": { "id": "sess-multi" }
            }),
            // Turn 1: user
            json!({
                "timestamp": "2026-03-01T10:00:01Z",
                "type": "response_item",
                "payload": {
                    "id": "u1", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "first question" }]
                }
            }),
            json!({
                "timestamp": "2026-03-01T10:00:01Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "message": "first question" }
            }),
            // Turn 1: assistant
            json!({
                "timestamp": "2026-03-01T10:00:02Z",
                "type": "response_item",
                "payload": {
                    "id": "a1", "type": "message", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "first answer" }]
                }
            }),
            json!({
                "timestamp": "2026-03-01T10:00:02Z",
                "type": "event_msg",
                "payload": { "type": "agent_message", "message": "first answer" }
            }),
            // Turn 2: user
            json!({
                "timestamp": "2026-03-01T10:00:03Z",
                "type": "response_item",
                "payload": {
                    "id": "u2", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "follow-up" }]
                }
            }),
            json!({
                "timestamp": "2026-03-01T10:00:03Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "message": "follow-up" }
            }),
            // Turn 2: assistant
            json!({
                "timestamp": "2026-03-01T10:00:04Z",
                "type": "response_item",
                "payload": {
                    "id": "a2", "type": "message", "role": "assistant",
                    "content": [{ "type": "output_text", "text": "second answer" }]
                }
            }),
            json!({
                "timestamp": "2026-03-01T10:00:04Z",
                "type": "event_msg",
                "payload": { "type": "agent_message", "message": "second answer" }
            }),
            // Turn 3: user (final, no assistant reply yet)
            json!({
                "timestamp": "2026-03-01T10:00:05Z",
                "type": "response_item",
                "payload": {
                    "id": "u3", "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "one more thing" }]
                }
            }),
            json!({
                "timestamp": "2026-03-01T10:00:05Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "message": "one more thing" }
            }),
        ];

        let content = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{content}\n")).expect("fixture should be written");

        let messages = load_messages(
            rollout_path
                .to_str()
                .expect("rollout path should be valid UTF-8"),
        )
        .expect("rollout should be parsed");

        // 5 messages: user, assistant, user, assistant, user (no duplicates)
        // Without the fix this would be 10 messages.
        assert_eq!(messages.len(), 5);

        let expected = [
            ("user", "first question"),
            ("assistant", "first answer"),
            ("user", "follow-up"),
            ("assistant", "second answer"),
            ("user", "one more thing"),
        ];
        for (i, (msg_type, text)) in expected.iter().enumerate() {
            assert_eq!(messages[i].message_type, *msg_type, "message {i} type");
            let actual_text = messages[i]
                .content
                .as_ref()
                .and_then(Value::as_array)
                .and_then(|arr| arr[0].get("text"))
                .and_then(Value::as_str);
            assert_eq!(actual_text, Some(*text), "message {i} content");
        }
    }

    /// Instructions Codex sends as `developer` messages are a system prompt
    /// card, not an assistant reply; the user's prompt and the reply keep
    /// their roles.
    #[test]
    #[serial]
    fn load_messages_shows_developer_instructions_as_a_system_prompt() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout_path = sessions_dir.join("rollout-developer.jsonl");
        let item = |id: &str, role: &str, kind: &str, text: &str| {
            json!({
                "timestamp": "2026-11-24T10:00:00Z",
                "type": "response_item",
                "payload": { "id": id, "type": "message", "role": role,
                    "content": [{ "type": kind, "text": text }] }
            })
        };
        let lines = [
            json!({ "timestamp": "2026-11-24T10:00:00Z", "type": "session_meta", "payload": { "id": "sess-dev" } }),
            item(
                "d1",
                "developer",
                "input_text",
                "## Memory\nUse the memory folder.",
            ),
            item("u1", "user", "input_text", "fix the bug"),
            item("a1", "assistant", "output_text", "done"),
        ];
        let content = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{content}\n")).expect("fixture should be written");

        let messages = load_messages(rollout_path.to_str().expect("UTF-8 path"))
            .expect("rollout should be parsed");
        let kinds: Vec<_> = messages
            .iter()
            .map(|m| (m.message_type.as_str(), m.subtype.as_deref()))
            .collect();
        assert_eq!(
            kinds,
            [
                ("system", Some("system_prompt")),
                ("user", None),
                ("assistant", None)
            ]
        );
    }

    #[test]
    #[serial]
    fn load_sessions_includes_archived_sessions() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("02")
            .join("21");
        let archived_dir = codex_home.join("archived_sessions");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        fs::create_dir_all(&archived_dir).expect("archived dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);

        let project_cwd = crate::test_utils::abs("Users/jack/client/claude-code-history-viewer");
        let project_cwd = project_cwd.as_str();
        let active_rollout = sessions_dir.join("rollout-active.jsonl");
        let archived_rollout = archived_dir.join("rollout-archived.jsonl");
        let active_lines = [
            json!({
                "type": "session_meta",
                "payload": { "id": "active-session", "cwd": project_cwd }
            }),
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "created_at": "2026-02-21T10:00:00Z",
                    "content": [{ "type": "input_text", "text": "active" }]
                }
            }),
        ];
        let archived_lines = [
            json!({
                "type": "session_meta",
                "payload": { "id": "archived-session", "cwd": project_cwd }
            }),
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "created_at": "2026-02-21T11:00:00Z",
                    "content": [{ "type": "input_text", "text": "archived" }]
                }
            }),
        ];
        let active_content = active_lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let archived_content = archived_lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&active_rollout, format!("{active_content}\n"))
            .expect("active fixture should be written");
        fs::write(&archived_rollout, format!("{archived_content}\n"))
            .expect("archived fixture should be written");

        let sessions = load_sessions(&format!("codex://{project_cwd}"), false)
            .expect("sessions should be loaded");

        assert_eq!(sessions.len(), 2);
        let sep = std::path::MAIN_SEPARATOR;
        assert!(sessions
            .iter()
            .any(|s| s.file_path.contains(&format!("{sep}sessions{sep}"))));
        assert!(sessions.iter().any(|s| s
            .file_path
            .contains(&format!("{sep}archived_sessions{sep}"))));
    }

    #[test]
    #[serial]
    fn missing_cwd_sessions_load_from_unknown_project() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("02")
            .join("21");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);

        let rollout_path = sessions_dir.join("rollout-no-cwd.jsonl");
        let lines = [
            json!({
                "type": "session_meta",
                "payload": { "id": "no-cwd-session" }
            }),
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "created_at": "2026-02-21T10:00:00Z",
                    "content": [{ "type": "input_text", "text": "missing cwd" }]
                }
            }),
        ];
        let content = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{content}\n")).expect("fixture should be written");

        let projects = scan_projects_from_path(
            codex_home
                .to_str()
                .expect("codex home path should be valid UTF-8"),
        )
        .expect("projects should be scanned");
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].path, "codex://unknown");

        let sessions = load_sessions("codex://unknown", false).expect("sessions should be loaded");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].actual_session_id, "no-cwd-session");
    }

    #[test]
    #[serial]
    fn load_sessions_uses_codex_native_title_from_state_db() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("02")
            .join("21");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);

        let project_cwd = crate::test_utils::abs("Users/jack/client/claude-code-history-viewer");
        let project_cwd = project_cwd.as_str();
        write_codex_rollout(
            &sessions_dir,
            "rollout-native-title.jsonl",
            "native-title-session",
            project_cwd,
            "Original first prompt",
        );
        create_codex_state_db(
            &codex_home,
            &[(
                "native-title-session",
                "Pinned Codex title",
                "Original first prompt",
            )],
        );

        let sessions = load_sessions(&format!("codex://{project_cwd}"), false)
            .expect("sessions should be loaded");

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].summary.as_deref(), Some("Pinned Codex title"));
        assert!(sessions[0].is_renamed);
    }

    #[test]
    #[serial]
    fn rename_session_title_updates_codex_state_db_and_resets_to_first_prompt() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("02")
            .join("21");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);

        let rollout_path = write_codex_rollout(
            &sessions_dir,
            "rollout-rename-title.jsonl",
            "rename-title-session",
            &crate::test_utils::abs("Users/jack/client/claude-code-history-viewer"),
            "Original first prompt",
        );
        create_codex_state_db(
            &codex_home,
            &[(
                "rename-title-session",
                "Original first prompt",
                "Original first prompt",
            )],
        );

        let result = rename_session_title(
            rollout_path
                .to_str()
                .expect("rollout path should be valid UTF-8"),
            "  Better Codex title  ",
        )
        .expect("rename should update state db");

        assert_eq!(result.previous_title, "Original first prompt");
        assert_eq!(result.new_title, "Better Codex title");

        let conn = Connection::open(codex_home.join(STATE_DB_FILENAME))
            .expect("codex state db should be readable");
        let title: String = conn
            .query_row(
                "SELECT title FROM threads WHERE id = ?1",
                rusqlite::params!["rename-title-session"],
                |row| row.get(0),
            )
            .expect("renamed title should be readable");
        assert_eq!(title, "Better Codex title");

        let reset = rename_session_title(
            rollout_path
                .to_str()
                .expect("rollout path should be valid UTF-8"),
            "",
        )
        .expect("reset should update state db");
        assert_eq!(reset.previous_title, "Better Codex title");
        assert_eq!(reset.new_title, "Original first prompt");
    }

    #[test]
    #[serial]
    fn delete_session_title_removes_only_the_matching_thread_row() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("02")
            .join("21");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);

        let rollout_path = write_codex_rollout(
            &sessions_dir,
            "rollout-delete-cleanup.jsonl",
            "delete-cleanup-session",
            &crate::test_utils::abs("Users/jack/client/claude-code-history-viewer"),
            "Original first prompt",
        );
        create_codex_state_db(
            &codex_home,
            &[
                (
                    "delete-cleanup-session",
                    "Pinned title",
                    "Original first prompt",
                ),
                ("unrelated-session", "Keep me", "other prompt"),
            ],
        );

        delete_session_title(
            rollout_path
                .to_str()
                .expect("rollout path should be valid UTF-8"),
        )
        .expect("delete should clean the thread row");

        let conn = Connection::open(codex_home.join(STATE_DB_FILENAME))
            .expect("codex state db should be readable");
        let removed: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM threads WHERE id = ?1",
                rusqlite::params!["delete-cleanup-session"],
                |row| row.get(0),
            )
            .expect("count query should run");
        assert_eq!(removed, 0, "deleted session's thread row should be gone");

        let kept: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM threads WHERE id = ?1",
                rusqlite::params!["unrelated-session"],
                |row| row.get(0),
            )
            .expect("count query should run");
        assert_eq!(kept, 1, "unrelated thread rows must be untouched");
    }

    #[test]
    #[serial]
    fn delete_session_title_is_noop_without_state_db() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("02")
            .join("21");
        fs::create_dir_all(&sessions_dir).expect("sessions dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);

        let rollout_path = write_codex_rollout(
            &sessions_dir,
            "rollout-no-state-db.jsonl",
            "no-db-session",
            "/tmp/project",
            "hello",
        );
        // No state_5.sqlite exists — cleanup must be a no-op, not an error.
        assert!(delete_session_title(
            rollout_path
                .to_str()
                .expect("rollout path should be valid UTF-8"),
        )
        .is_ok());
    }

    #[test]
    #[serial]
    fn load_messages_accepts_archived_session_path() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let codex_home = tmp.path().join("codex-home");
        let archived_dir = codex_home.join("archived_sessions");
        fs::create_dir_all(&archived_dir).expect("archived dir should be created");
        let _guard = EnvVarGuard::set("CODEX_HOME", &codex_home);
        let rollout_path = archived_dir.join("rollout-archived-only.jsonl");
        let lines = [
            json!({
                "type": "session_meta",
                "payload": { "id": "archived-session", "cwd": "/tmp/project" }
            }),
            json!({
                "type": "response_item",
                "payload": {
                    "id": "item-1",
                    "type": "message",
                    "role": "assistant",
                    "created_at": "2026-02-21T10:00:00Z",
                    "content": [{ "type": "output_text", "text": "ok" }]
                }
            }),
        ];
        let content = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{content}\n")).expect("fixture should be written");

        let messages = load_messages(
            rollout_path
                .to_str()
                .expect("rollout path should be valid UTF-8"),
        )
        .expect("archived rollout should be parsed");

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id, "archived-session");
    }

    /// Helper: write `lines` as one JSON-per-line into a fresh rollout file
    /// and run `extract_session_info` against it. Returns the resulting
    /// `SessionInfo`. Used by the env-context-skip tests below.
    fn run_extract_session_info_on_lines(lines: Vec<Value>) -> SessionInfo {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("rollout-2026-05-13.jsonl");
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{body}\n")).expect("rollout fixture should be written");
        extract_session_info(&rollout_path).expect("extract_session_info should succeed")
    }

    fn run_extract_project_scan_info_on_lines(lines: Vec<Value>) -> ProjectScanInfo {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("rollout-2026-05-13.jsonl");
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{body}\n")).expect("rollout fixture should be written");
        extract_project_scan_info(&rollout_path).expect("extract_project_scan_info should succeed")
    }

    fn session_meta_line() -> Value {
        json!({
            "timestamp": "2026-05-13T08:00:00Z",
            "type": "session_meta",
            "payload": { "id": "sess-env-ctx", "cwd": "/tmp/proj" }
        })
    }

    fn user_message_line(timestamp: &str, text: &str) -> Value {
        json!({
            "timestamp": timestamp,
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": text }]
            }
        })
    }

    const ENV_CONTEXT_BLOCK: &str = "<environment_context>\n  <cwd>/tmp/proj</cwd>\n  <shell>powershell</shell>\n  <current_date>2026-05-13</current_date>\n  <timezone>Asia/Shanghai</timezone>\n</environment_context>";

    #[test]
    fn project_scan_info_uses_lightweight_metadata() {
        let info = run_extract_project_scan_info_on_lines(vec![
            session_meta_line(),
            json!({
                "timestamp": "2026-05-13T08:00:01Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "message": "duplicate event" }
            }),
            json!({
                "timestamp": "2026-05-13T08:00:02Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "hello" }]
                }
            }),
            json!({
                "timestamp": "2026-05-13T08:00:03Z",
                "type": "response_item",
                "payload": {
                    "type": "function_call",
                    "name": "exec_command",
                    "arguments": "{}"
                }
            }),
            json!({
                "timestamp": "2026-05-13T08:00:04Z",
                "type": "response_item",
                "payload": { "type": "reasoning", "summary": [] }
            }),
            json!({
                "timestamp": "2026-05-13T08:00:05Z",
                "type": "response_item",
                "payload": {
                    "type": "function_call_output",
                    "call_id": "call-1",
                    "output": "done"
                }
            }),
        ]);

        assert_eq!(info.cwd.as_deref(), Some("/tmp/proj"));
        assert!(info.message_count > 0);
        assert_ne!(info.last_modified, "");
    }

    #[test]
    fn json_field_matcher_accepts_whitespace_around_colon() {
        let line = br#"{ "type" : "response_item", "payload": { "type" : "message" } }"#;

        assert!(has_json_string_field_value(
            line,
            JSON_TYPE_KEY,
            b"response_item"
        ));
        assert!(has_json_string_field_value(line, JSON_TYPE_KEY, b"message"));
    }

    #[test]
    /// First user message is an auto-injected `<environment_context>` block;
    /// second user message is a real prompt — the summary should be the
    /// real prompt, not the env-context block.
    fn extract_session_info_skips_environment_context_wrapper() {
        let info = run_extract_session_info_on_lines(vec![
            session_meta_line(),
            user_message_line("2026-05-13T08:00:01Z", ENV_CONTEXT_BLOCK),
            user_message_line(
                "2026-05-13T08:00:02Z",
                "Please review my PR for the Antigravity provider.",
            ),
        ]);

        assert_eq!(
            info.summary.as_deref(),
            Some("Please review my PR for the Antigravity provider.")
        );
        // message_count counts *every* response_item type=message,
        // including the skipped wrapper, so the count surfaces real
        // activity volume.
        assert_eq!(info.message_count, 2);
    }

    #[test]
    /// First user message is a real prompt — extractor must not regress
    /// pre-existing behaviour for sessions without an env-context wrapper.
    fn extract_session_info_uses_first_real_user_prompt() {
        let info = run_extract_session_info_on_lines(vec![
            session_meta_line(),
            user_message_line("2026-05-13T08:00:01Z", "fix the WSL crash"),
            user_message_line("2026-05-13T08:00:02Z", "second message"),
        ]);

        assert_eq!(info.summary.as_deref(), Some("fix the WSL crash"));
        assert_eq!(info.message_count, 2);
    }

    #[test]
    /// Session contains only auto-injected wrapper messages and no real
    /// prompt — summary stays None, matching legacy empty-session behaviour.
    fn extract_session_info_env_context_only_yields_no_summary() {
        let info = run_extract_session_info_on_lines(vec![
            session_meta_line(),
            user_message_line("2026-05-13T08:00:01Z", ENV_CONTEXT_BLOCK),
        ]);

        assert!(
            info.summary.is_none(),
            "env-context-only sessions should not produce a misleading summary; got {:?}",
            info.summary
        );
        // The wrapper still counts as a message — only the summary is gated.
        assert_eq!(info.message_count, 1);
    }

    fn session_meta_line_with(timestamp: &str, id: &str, cwd: &str) -> Value {
        json!({
            "timestamp": timestamp,
            "type": "session_meta",
            "payload": { "id": id, "cwd": cwd }
        })
    }

    #[test]
    /// `codex fork` creates the new rollout with its own `session_meta` first,
    /// then replays the source rollout verbatim — including the source's
    /// `session_meta` line. The first meta is the file's identity; later metas
    /// are replayed history and must not override it (issue #451: forked
    /// sessions vanished because the session filter used the last meta's cwd
    /// while project scanning used the first).
    fn extract_session_info_keeps_first_session_meta_on_forked_rollout() {
        let info = run_extract_session_info_on_lines(vec![
            session_meta_line_with("2026-05-13T08:00:00Z", "sess-fork-new", "/tmp/proj-b"),
            session_meta_line_with("2026-05-12T08:00:00Z", "sess-orig", "/tmp/proj-a"),
            user_message_line("2026-05-13T08:00:01Z", "continue from the forked session"),
        ]);

        assert_eq!(info.session_id, "sess-fork-new");
        assert_eq!(info.cwd.as_deref(), Some("/tmp/proj-b"));
    }

    #[test]
    /// Messages replayed after the source's `session_meta` line in a forked
    /// rollout must carry the forked file's own session id, not the source's.
    fn parse_rollout_file_keeps_first_session_meta_id_on_forked_rollout() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("rollout-2026-05-13.jsonl");
        let lines = [
            session_meta_line_with("2026-05-13T08:00:00Z", "sess-fork-new", "/tmp/proj-b"),
            session_meta_line_with("2026-05-12T08:00:00Z", "sess-orig", "/tmp/proj-a"),
            user_message_line("2026-05-13T08:00:01Z", "continue from the forked session"),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{body}\n")).expect("rollout fixture should be written");

        let messages =
            parse_rollout_file(&rollout_path).expect("parse_rollout_file should succeed");

        assert!(!messages.is_empty());
        assert!(
            messages.iter().all(|m| m.session_id == "sess-fork-new"),
            "all messages should carry the forked file's own session id; got {:?}",
            messages
                .iter()
                .map(|m| m.session_id.clone())
                .collect::<Vec<_>>()
        );
    }

    fn turn_context_line(timestamp: &str, cwd: &str) -> Value {
        json!({
            "timestamp": timestamp,
            "type": "turn_context",
            "payload": { "turn_id": "turn-1", "cwd": cwd, "model": "gpt-5" }
        })
    }

    fn write_rollout_lines(dir: &Path, file_name: &str, lines: &[Value]) -> std::path::PathBuf {
        let rollout_path = dir.join(file_name);
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&rollout_path, format!("{body}\n")).expect("rollout fixture should be written");
        rollout_path
    }

    #[test]
    #[serial]
    fn search_rejects_unselected_projects_before_decoding_and_skips_zero_limit() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join("sessions");
        let archive = tmp.path().join("archived_sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(&archive).unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let time = "2026-02-01T11:30:00Z";
        let selected = write_rollout_lines(
            &sessions,
            "rollout-selected.jsonl",
            &[
                session_meta_line_with(time, "selected", "/one/shared"),
                user_message_line(time, "needle"),
            ],
        );
        let excluded = format!(
            "{}\n{}\n",
            session_meta_line_with(time, "excluded", "/two/shared"),
            user_message_line(time, "needle")
        );
        write_compressed_rollout(&archive, &zstd::encode_all(excluded.as_bytes(), 1).unwrap());
        let _guard = EnvVarGuard::set("CODEX_HOME", tmp.path());
        let full_reads = || {
            FULL_READS
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.starts_with(&root))
                .cloned()
                .collect::<Vec<_>>()
        };

        let hits = search(
            "needle",
            1,
            &json!({"projectPaths":["codex:///one/shared"]}),
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, "selected");
        assert_eq!(full_reads(), [selected.canonicalize().unwrap()]);
        assert!(search("needle", 0, &json!({})).unwrap().is_empty());
        assert_eq!(full_reads().len(), 1);
    }

    #[test]
    #[serial]
    fn search_ranks_all_batches_by_absolute_time_then_unparseable_labels() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("sessions");
        fs::create_dir_all(&dir).unwrap();
        for i in 0..35 {
            let stamp = match i {
                0 => "unparseable".to_owned(),
                1 => "zz".to_owned(),
                2 => "2026-02-01T16:20:00+05:00".to_owned(),
                _ => format!("2026-02-01T11:{i:02}:01Z"),
            };
            let id = format!("batch-{i}");
            write_rollout_lines(
                &dir,
                &format!("rollout-{id}.jsonl"),
                &[
                    session_meta_line_with(&stamp, &id, "/work"),
                    user_message_line(&stamp, "needle"),
                ],
            );
        }

        let _guard = EnvVarGuard::set("CODEX_HOME", tmp.path());
        let all = search("needle", 50, &json!({})).unwrap();
        let ids: Vec<_> = all.iter().map(|m| m.session_id.as_str()).collect();
        assert_eq!(ids.len(), 35);
        assert_eq!(&ids[13..16], ["batch-21", "batch-20", "batch-2"]);
        assert_eq!(&ids[33..], ["batch-1", "batch-0"]);
        let top = search("needle", 15, &json!({})).unwrap();
        assert_eq!(top.len(), 15);
        for (a, b) in all.iter().zip(top) {
            assert_eq!(
                serde_json::to_value(a).unwrap(),
                serde_json::to_value(b).unwrap()
            );
        }
    }

    #[test]
    fn search_prefilter_ignores_reasoning_token_counters_and_unrelated_joined_commands() {
        let tmp = TempDir::new().unwrap();
        let time = "2026-02-01T11:30:00Z";
        let path = write_rollout_lines(
            tmp.path(),
            "rollout-counter.jsonl",
            &[
                json!({"type":"event_msg","timestamp":time,"payload":{
                    "type":"token_count","info":{"last_token_usage":{"reasoning_output_tokens":2}}}}),
                user_message_line(time, "plain text"),
            ],
        );
        assert!(!RolloutQuery::new("log 2398/0 ").may_match(&path));
        let shell = write_rollout_lines(
            tmp.path(),
            "rollout-shell.jsonl",
            &[json!({"type":"response_item","timestamp":time,"payload":{
                "type":"function_call","name":"exec_command","call_id":"cmd",
                "arguments":json!({"cmd":["printf","sample"]}).to_string()}})],
        );
        assert!(!RolloutQuery::new("log 2398/0 ").may_match(&shell));
        assert!(RolloutQuery::new("printf sample").may_match(&shell));
        assert!(RolloutQuery::new("bash").may_match(&shell));
    }

    #[test]
    #[serial]
    fn search_finds_displayed_compaction_and_joined_commands_in_compressed_history() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("archived_sessions");
        fs::create_dir_all(&dir).unwrap();
        let time = "2026-02-01T11:30:00Z";
        let raw = [
            session_meta_line_with(time, "archived", "/work"),
            json!({"type":"compacted","timestamp":time,"payload":{}}),
            json!({"type":"event_msg","timestamp":time,"payload":{"type":"context_compacted"}}),
            json!({"type":"response_item","timestamp":time,"payload":{
                "type":"local_shell_call","call_id":"one","action":{"command":["echo","토끼"]}}}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        write_compressed_rollout(&dir, &zstd::encode_all(raw.as_bytes(), 1).unwrap());
        let _guard = EnvVarGuard::set("CODEX_HOME", tmp.path());
        for query in [
            "Conversation compacted",
            "context compacted",
            "echo 토끼",
            "Bash",
        ] {
            let hits = search(query, 10, &json!({})).unwrap();
            assert_eq!(hits.len(), 1, "{query}");
            assert_eq!(hits[0].session_id, "archived");
        }
    }

    #[test]
    #[serial]
    fn search_prioritizes_conversation_text_over_tool_matches() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let sessions_dir = tmp.path().join("sessions/2026/08/13");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");

        let mut lines = vec![session_meta_line_with(
            "2026-08-13T08:00:00Z",
            "sess-wallpaper",
            "/tmp/windows_remote_dev",
        )];
        for index in 0..101 {
            lines.push(json!({
                "timestamp": format!("2026-08-13T08:00:{:02}Z", index % 60),
                "type": "response_item",
                "payload": {
                    "type": "function_call",
                    "id": format!("tool-{index}"),
                    "call_id": format!("call-{index}"),
                    "name": "exec_command",
                    "arguments": json!({ "cmd": format!("rg wallpaper file-{index}") }).to_string()
                }
            }));
        }
        lines.push(user_message_line(
            "2026-08-13T09:00:00Z",
            "Please diagnose the Windows wallpaper problem.",
        ));
        write_rollout_lines(
            &sessions_dir,
            "rollout-2026-08-13T08-00-00-sess-wallpaper.jsonl",
            &lines,
        );

        let _guard = EnvVarGuard::set("CODEX_HOME", tmp.path());
        let results = search("wallpaper", 1, &json!({})).expect("Codex search should succeed");

        assert_eq!(results.len(), 1);
        assert!(crate::utils::search_message_text_case_insensitive(
            &results[0],
            "wallpaper"
        ));
        assert_eq!(results[0].message_type, "user");
        assert_eq!(
            results[0].project_name.as_deref(),
            Some("windows_remote_dev")
        );
    }

    #[test]
    #[serial]
    fn search_ignores_developer_instruction_matches() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let sessions_dir = tmp.path().join("sessions/2026/08/13");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");
        write_rollout_lines(
            &sessions_dir,
            "rollout-2026-08-13T08-00-00-developer-only.jsonl",
            &[
                session_meta_line_with(
                    "2026-08-13T08:00:00Z",
                    "sess-developer-only",
                    "/tmp/project",
                ),
                json!({
                    "timestamp": "2026-08-13T08:00:01Z",
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "developer",
                        "content": [{
                            "type": "input_text",
                            "text": "Internal wallpaper instruction"
                        }]
                    }
                }),
                user_message_line("2026-08-13T08:00:02Z", "A different question"),
            ],
        );

        let _guard = EnvVarGuard::set("CODEX_HOME", tmp.path());
        let results = search("wallpaper", 100, &json!({})).expect("Codex search should succeed");

        assert!(results.is_empty());
    }

    #[test]
    #[serial]
    fn search_distinguishes_same_named_project_paths_before_limit() {
        let tmp = TempDir::new().expect("temp dir");
        let sessions_dir = tmp.path().join("sessions/2026/08/13");
        fs::create_dir_all(&sessions_dir).expect("sessions directory");
        for (id, cwd, hour) in [
            ("selected", "/work/client-a/app", "08"),
            ("newer", "/work/client-b/app", "09"),
        ] {
            write_rollout_lines(
                &sessions_dir,
                &format!("rollout-2026-08-13T{hour}-00-00-{id}.jsonl"),
                &[
                    session_meta_line_with(&format!("2026-08-13T{hour}:00:00Z"), id, cwd),
                    user_message_line(&format!("2026-08-13T{hour}:00:01Z"), "shared needle"),
                ],
            );
        }
        let _guard = EnvVarGuard::set("CODEX_HOME", tmp.path());
        let selected = search(
            "needle",
            1,
            &json!({
                "projectPaths": ["codex:///work/client-a/app"]
            }),
        )
        .expect("scoped search");
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].session_id, "selected");
        assert_eq!(selected[0].project_name.as_deref(), Some("app"));
        let serialized = serde_json::to_value(&selected[0]).expect("serialize search hit");
        assert_eq!(serialized["projectPath"], "codex:///work/client-a/app");

        // Older callers can still request a name, intentionally matching both roots.
        let legacy = search("needle", 10, &json!({"projects": ["app"]})).expect("legacy search");
        assert_eq!(legacy.len(), 2);
        assert!(search(
            "needle",
            10,
            &json!({
                "projectPaths": ["codex:///missing/app"]
            })
        )
        .expect("missing path search")
        .is_empty());
    }

    #[test]
    #[serial]
    fn search_applies_role_and_project_filters_before_limit() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let sessions_dir = tmp.path().join("sessions/2026/08/13");
        fs::create_dir_all(&sessions_dir).expect("sessions directory should be created");

        write_rollout_lines(
            &sessions_dir,
            "rollout-2026-08-13T08-00-00-selected.jsonl",
            &[
                session_meta_line_with(
                    "2026-08-13T08:00:00Z",
                    "sess-selected",
                    "/tmp/windows_remote_dev",
                ),
                user_message_line(
                    "2026-08-13T08:00:01Z",
                    "The selected wallpaper conversation.",
                ),
            ],
        );
        write_rollout_lines(
            &sessions_dir,
            "rollout-2026-08-13T09-00-00-newer.jsonl",
            &[
                session_meta_line_with("2026-08-13T09:00:00Z", "sess-newer", "/tmp/other_project"),
                json!({
                    "timestamp": "2026-08-13T09:00:01Z",
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{
                            "type": "output_text",
                            "text": "A newer wallpaper conversation."
                        }]
                    }
                }),
            ],
        );

        let _guard = EnvVarGuard::set("CODEX_HOME", tmp.path());
        let filters = json!({
            "messageType": "user",
            "projects": ["windows_remote_dev"]
        });
        let results = search("wallpaper", 1, &filters).expect("Codex search should succeed");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].session_id, "sess-selected");
        assert_eq!(results[0].message_type, "user");
        assert_eq!(
            results[0].project_name.as_deref(),
            Some("windows_remote_dev")
        );
    }

    #[test]
    /// Newer Codex builds can leave rollouts with no `session_meta` line at
    /// all (issue #451 follow-up). Identity must then come from fallbacks:
    /// cwd from the LAST `turn_context` (a fork replays the source's turn
    /// contexts first, so the last one is where the session actually runs)
    /// and the session id from the rollout filename.
    fn extract_session_info_falls_back_when_rollout_has_no_session_meta() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = write_rollout_lines(
            tmp.path(),
            "rollout-2026-07-09T10-00-00-019cf000-aaaa-7000-8000-f986e7b4c56a.jsonl",
            &[
                turn_context_line("2026-07-09T10:00:00Z", "/tmp/proj-a"),
                user_message_line("2026-07-09T10:00:01Z", "replayed from the source session"),
                turn_context_line("2026-07-09T10:00:02Z", "/tmp/proj-b"),
                user_message_line("2026-07-09T10:00:03Z", "continue in the fork's folder"),
            ],
        );

        let info = extract_session_info(&rollout_path).expect("extract_session_info");
        assert_eq!(info.cwd.as_deref(), Some("/tmp/proj-b"));
        assert_eq!(info.session_id, "019cf000-aaaa-7000-8000-f986e7b4c56a");

        let cwd = extract_session_cwd(&rollout_path).expect("extract_session_cwd");
        assert_eq!(cwd.as_deref(), Some("/tmp/proj-b"));
    }

    #[test]
    /// `session_meta`, when present, still wins over any `turn_context` fallback.
    fn extract_session_info_prefers_session_meta_over_turn_context() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = write_rollout_lines(
            tmp.path(),
            "rollout-2026-07-09T10-00-00-019cf000-bbbb-7000-8000-f986e7b4c56a.jsonl",
            &[
                session_meta_line_with("2026-07-09T10:00:00Z", "sess-meta", "/tmp/proj-meta"),
                turn_context_line("2026-07-09T10:00:01Z", "/tmp/proj-turn"),
                user_message_line("2026-07-09T10:00:02Z", "hello"),
            ],
        );

        let info = extract_session_info(&rollout_path).expect("extract_session_info");
        assert_eq!(info.cwd.as_deref(), Some("/tmp/proj-meta"));
        assert_eq!(info.session_id, "sess-meta");
        assert_eq!(
            extract_session_cwd(&rollout_path).unwrap().as_deref(),
            Some("/tmp/proj-meta")
        );
    }

    #[test]
    /// Messages in a meta-less rollout carry the filename-derived session id.
    fn parse_rollout_file_uses_filename_session_id_without_meta() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = write_rollout_lines(
            tmp.path(),
            "rollout-2026-07-09T10-00-00-019cf000-cccc-7000-8000-f986e7b4c56a.jsonl",
            &[
                turn_context_line("2026-07-09T10:00:00Z", "/tmp/proj-b"),
                user_message_line("2026-07-09T10:00:01Z", "no meta anywhere"),
            ],
        );

        let messages = parse_rollout_file(&rollout_path).expect("parse_rollout_file");
        assert!(!messages.is_empty());
        assert!(messages
            .iter()
            .all(|m| m.session_id == "019cf000-cccc-7000-8000-f986e7b4c56a"));
    }

    #[test]
    /// Codex compresses old rollouts to `.jsonl.zst`; they must stay
    /// discoverable and parseable, and a compressed file whose plain twin
    /// exists must be skipped (the plain one is the materialized, current
    /// version).
    fn compressed_rollouts_are_discovered_and_parsed() {
        let tmp = TempDir::new().expect("temp dir should be created");

        let lines = [
            session_meta_line_with("2026-07-09T10:00:00Z", "sess-zst", "/tmp/proj-z"),
            user_message_line("2026-07-09T10:00:01Z", "hello from a compressed rollout"),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let compressed = zstd::encode_all(body.as_bytes(), 3).expect("zstd encode");
        let zst_path = tmp
            .path()
            .join("rollout-2026-07-09T10-00-00-019cf000-dddd-7000-8000-f986e7b4c56a.jsonl.zst");
        fs::write(&zst_path, compressed).expect("write zst fixture");

        assert!(is_rollout_jsonl(&zst_path));
        assert!(is_discoverable_rollout(&zst_path));

        let info = extract_session_info(&zst_path).expect("extract_session_info on zst");
        assert_eq!(info.session_id, "sess-zst");
        assert_eq!(info.cwd.as_deref(), Some("/tmp/proj-z"));

        let messages = parse_rollout_file(&zst_path).expect("parse zst rollout");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id, "sess-zst");

        // Once the plain twin exists, the compressed copy is no longer listed.
        let plain_path = zst_path.with_extension("");
        fs::write(&plain_path, format!("{body}\n")).expect("write plain twin");
        assert!(!is_discoverable_rollout(&zst_path));
        assert!(is_discoverable_rollout(&plain_path));
    }

    fn write_compressed_rollout(dir: &Path, bytes: &[u8]) -> PathBuf {
        let path =
            dir.join("rollout-2026-07-09T10-00-00-019cf000-ffff-7000-8000-f986e7b4c56a.jsonl.zst");
        fs::write(&path, bytes).expect("write zst fixture");
        path
    }

    #[test]
    /// The cwd lookup stops decompressing at `session_meta`: it must not
    /// depend on anything after it, such as a damaged tail.
    fn extract_session_cwd_stops_decompressing_at_session_meta() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let meta = session_meta_line_with("2026-07-09T10:00:00Z", "sess-zst", "/tmp/proj-z");
        let mut bytes = zstd::encode_all(format!("{meta}\n").as_bytes(), 3).expect("zstd encode");
        bytes.extend_from_slice(b"not a zstd frame");
        let path = write_compressed_rollout(tmp.path(), &bytes);

        assert_eq!(
            extract_session_cwd(&path).unwrap().as_deref(),
            Some("/tmp/proj-z")
        );
        // Only the discovery probe can stop early. Full reads must reject
        // a bad tail rather than publishing incomplete messages or totals.
        assert!(parse_rollout_file(&path).is_err());
        assert!(extract_session_info(&path).is_err());
    }

    #[test]
    /// Without `session_meta`, a compressed rollout is still read to the end
    /// and the last `turn_context` wins, CRLF and a missing final newline
    /// included.
    fn extract_session_cwd_falls_back_for_compressed_rollout_without_meta() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let body = format!(
            "{}\r\n{}",
            turn_context_line("2026-07-09T10:00:00Z", "/tmp/proj-a"),
            turn_context_line("2026-07-09T10:00:02Z", "/tmp/proj-b"),
        );
        let bytes = zstd::encode_all(body.as_bytes(), 3).expect("zstd encode");
        let path = write_compressed_rollout(tmp.path(), &bytes);

        assert_eq!(
            extract_session_cwd(&path).unwrap().as_deref(),
            Some("/tmp/proj-b")
        );
    }

    #[test]
    /// Filename-derived session ids also work for compressed rollouts, whose
    /// `file_stem` still carries a ".jsonl" tail.
    fn session_id_from_rollout_filename_handles_zst() {
        assert_eq!(
            session_id_from_rollout_filename(Path::new(
                "rollout-2026-07-09T10-00-00-019cf000-eeee-7000-8000-f986e7b4c56a.jsonl.zst"
            )),
            Some("019cf000-eeee-7000-8000-f986e7b4c56a".to_string())
        );
        assert_eq!(
            session_id_from_rollout_filename(Path::new("rollout-short.jsonl")),
            None
        );
    }

    #[test]
    #[serial]
    fn watch_event_targets_the_rollout_project_and_keeps_the_session_path() {
        use notify_debouncer_mini::{DebouncedEvent, DebouncedEventKind};
        let _home = crate::test_utils::SandboxHome::new();
        let root = tempfile::TempDir::new().unwrap();
        let _codex = EnvVarGuard::set("CODEX_HOME", root.path());
        let body = br#"{"type":"session_meta","payload":{"id":"abc","cwd":"/work/project"}}"#;
        for (dir, name, content) in [
            ("sessions", "rollout-a.jsonl", body.to_vec()),
            (
                "archived_sessions",
                "rollout-b.jsonl.zst",
                zstd::encode_all(&body[..], 1).unwrap(),
            ),
        ] {
            let path = root.path().join(dir).join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, content).unwrap();
            let change = DebouncedEvent {
                path: path.clone(),
                kind: DebouncedEventKind::Any,
            };
            let event = crate::commands::watcher::to_file_watch_event(&change).unwrap();
            assert_eq!(event.project_path, "codex:///work/project");
            assert_eq!(event.session_path, path.to_string_lossy());
            assert!(crate::commands::watcher::to_file_watch_event(&change).is_none());
            fs::remove_file(&path).unwrap();
            let deletion = crate::commands::watcher::to_file_watch_event(&change).unwrap();
            assert_eq!(deletion.project_path, "codex://*");
        }
    }

    #[test]
    #[serial]
    /// The single-pass grouping lists exactly what the per-project loader
    /// does: plain and compressed, active and archived, with and without
    /// `session_meta`, and with no cwd at all.
    fn load_sessions_by_cwd_matches_per_project_loading() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let active = tmp.path().join("sessions/2026/07/09");
        let archived = tmp.path().join("archived_sessions");
        fs::create_dir_all(&active).unwrap();
        fs::create_dir_all(&archived).unwrap();
        let name = |index: u8| {
            format!("rollout-2026-07-09T10-00-00-019cf000-000{index}-7000-8000-f986e7b4c56a.jsonl")
        };
        let at = "2026-07-09T10:00:00Z";
        // Newer than the first /tmp/a rollout and discovered after it, so
        // the expected order differs from the discovery order.
        let later = "2026-07-09T12:00:00Z";
        let hello = user_message_line(at, "hello");

        write_rollout_lines(
            &active,
            &name(1),
            &[session_meta_line_with(at, "one", "/tmp/a"), hello.clone()],
        );
        write_rollout_lines(
            &archived,
            &name(2),
            &[
                turn_context_line(later, "/tmp/a"),
                user_message_line(later, "hello"),
            ],
        );
        write_rollout_lines(&archived, &name(3), std::slice::from_ref(&hello));
        let compressed = format!(
            "{}\n{hello}\n",
            session_meta_line_with(at, "four", "/tmp/b")
        );
        fs::write(
            archived.join(format!("{}.zst", name(4))),
            zstd::encode_all(compressed.as_bytes(), 3).unwrap(),
        )
        .unwrap();
        let _guard = EnvVarGuard::set("CODEX_HOME", tmp.path());

        let by_cwd = load_sessions_by_cwd().expect("grouped load");

        let mut cwds: Vec<&str> = by_cwd.keys().map(String::as_str).collect();
        cwds.sort_unstable();
        assert_eq!(cwds, ["/tmp/a", "/tmp/b", "unknown"]);
        for (cwd, grouped) in &by_cwd {
            let single = load_sessions(&format!("codex://{cwd}"), false).expect("load");
            assert_eq!(as_json(grouped), as_json(&single), "{cwd}");
        }
        assert_eq!(by_cwd["/tmp/a"].len(), 2);
    }

    fn as_json(sessions: &[ClaudeSession]) -> Vec<Value> {
        sessions
            .iter()
            .map(|session| serde_json::to_value(session).unwrap())
            .collect()
    }

    #[test]
    #[serial]
    /// The per-project loader first asks the cwd lookup (the first
    /// `session_meta` that carries a cwd), then the full parse (the first
    /// `session_meta`, else the last `turn_context`). It lists a rollout only
    /// when both agree, and the grouped loader must do the same.
    fn load_sessions_by_cwd_drops_a_rollout_with_conflicting_cwds() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let active = tmp.path().join("sessions/2026/07/09");
        fs::create_dir_all(&active).unwrap();
        let at = "2026-07-09T10:00:00Z";
        let hello = user_message_line(at, "hello");
        let meta_without_cwd = json!({
            "timestamp": at,
            "type": "session_meta",
            "payload": { "id": "conflict" }
        });
        write_rollout_lines(
            &active,
            "rollout-2026-07-09T10-00-00-019cf000-0001-7000-8000-f986e7b4c56a.jsonl",
            &[
                meta_without_cwd,
                session_meta_line_with(at, "replayed", "/tmp/a"),
                turn_context_line(at, "/tmp/b"),
                hello.clone(),
            ],
        );
        write_rollout_lines(
            &active,
            "rollout-2026-07-09T10-00-00-019cf000-0002-7000-8000-f986e7b4c56a.jsonl",
            &[session_meta_line_with(at, "plain", "/tmp/b"), hello],
        );
        let _guard = EnvVarGuard::set("CODEX_HOME", tmp.path());

        for cwd in ["/tmp/a", "/tmp/b"] {
            let grouped = load_sessions_by_cwd()
                .expect("grouped load")
                .remove(cwd)
                .unwrap_or_default();
            let single = load_sessions(&format!("codex://{cwd}"), false).expect("load");
            assert_eq!(as_json(&grouped), as_json(&single), "{cwd}");
        }
    }
}
