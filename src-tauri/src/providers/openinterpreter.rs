//! Open Interpreter provider (Rust v1.0).
//!
//! Open Interpreter v1.0 is a re-rooted fork of `OpenAI` Codex and writes the
//! IDENTICAL rollout JSONL format, under `~/.openinterpreter/sessions/**` (+
//! `archived_sessions/`). The home dir is overridable via `INTERPRETER_HOME`
//! (`CODEX_HOME` is deliberately ignored by Open Interpreter).
//!
//! Because the on-disk format is byte-compatible with Codex, this module reuses
//! the Codex rollout parser (`super::codex::parse_rollout_file`) and metadata
//! extractors, validating paths against the Open Interpreter root and re-tagging
//! the provider on the result. Projects group rollouts by `cwd`, like Codex.

use super::codex;
use super::scan_report::ScanReport;
use super::ProviderInfo;
use crate::commands::session::SearchFilters;
use crate::models::{ClaudeMessage, ClaudeProject, ClaudeSession};
use rayon::prelude::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const PROVIDER: &str = "openinterpreter";
const SCHEME: &str = "openinterpreter://";

/// Open Interpreter home: `$INTERPRETER_HOME` (if set + exists) else
/// `~/.openinterpreter`. Returns `None` unless the directory exists.
fn home_dir() -> Option<PathBuf> {
    if let Ok(home) = std::env::var("INTERPRETER_HOME") {
        let home = home.trim();
        if !home.is_empty() {
            let p = PathBuf::from(home);
            return if p.exists() { Some(p) } else { None };
        }
    }
    let p = crate::utils::home_dir()?.join(".openinterpreter");
    if p.exists() {
        Some(p)
    } else {
        None
    }
}

/// Detect an Open Interpreter installation.
pub fn detect() -> Option<ProviderInfo> {
    let base = home_dir()?;
    Some(ProviderInfo {
        id: PROVIDER.to_string(),
        display_name: "Open Interpreter".to_string(),
        is_available: !session_dirs(&ScanReport::default()).is_empty(),
        base_path: base.to_string_lossy().to_string(),
    })
}

/// Base path (the Open Interpreter home), for the file watcher.
pub fn get_base_path() -> Option<String> {
    home_dir().map(|p| p.to_string_lossy().to_string())
}

/// The existing `sessions/` and `archived_sessions/` roots under the OI
/// home; one that may not be looked at is recorded in `report`.
pub(crate) fn session_dirs(report: &ScanReport) -> Vec<PathBuf> {
    let Some(base) = home_dir() else {
        return Vec::new();
    };
    [base.join("sessions"), base.join("archived_sessions")]
        .into_iter()
        .filter(|p| report.is_dir(p))
        .collect()
}

/// All `rollout-*.jsonl` files under the OI session roots; what the walk
/// cannot read is recorded in `report`.
fn rollout_files(report: &ScanReport) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for dir in session_dirs(report) {
        for entry in report
            .walk(WalkDir::new(dir).min_depth(1))
            .filter(|e| e.file_type().is_file())
            .filter(|e| codex::is_discoverable_rollout(e.path()))
        {
            files.push(entry.path().to_path_buf());
        }
    }
    files
}

/// Project identity for a rollout `cwd` — shared by scan and search so
/// search hits group under the scanned project (#672).
fn project_path_for(cwd: &str) -> String {
    format!("{SCHEME}{cwd}")
}

/// Display name for a rollout `cwd` (its folder leaf, else the cwd itself).
fn project_name_for(cwd: &str) -> String {
    Path::new(cwd)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| cwd.to_string())
}

/// Scan Open Interpreter projects (rollouts grouped by `cwd`).
pub fn scan_projects() -> Result<Vec<ClaudeProject>, String> {
    scan_projects_reporting(&ScanReport::default())
}

/// [`scan_projects`], recording in `report` what it could not read.
#[allow(clippy::unnecessary_wraps)] // Result kept to match the provider interface.
pub(crate) fn scan_projects_reporting(report: &ScanReport) -> Result<Vec<ClaudeProject>, String> {
    struct Agg {
        session_count: usize,
        message_count: usize,
        last_modified: String,
    }
    let mut by_cwd: HashMap<String, Agg> = HashMap::new();

    for path in rollout_files(report) {
        if let Some(info) = report.read(&path, codex::extract_project_scan_info(&path)) {
            let cwd = info.cwd.clone().unwrap_or_else(|| "unknown".to_string());
            let e = by_cwd.entry(cwd).or_insert_with(|| Agg {
                session_count: 0,
                message_count: 0,
                last_modified: String::new(),
            });
            e.session_count += 1;
            e.message_count += info.message_count;
            if info.last_modified > e.last_modified {
                e.last_modified = info.last_modified;
            }
        }
    }

    let mut projects: Vec<ClaudeProject> = by_cwd
        .into_iter()
        .map(|(cwd, agg)| {
            let name = project_name_for(&cwd);
            ClaudeProject {
                name,
                path: project_path_for(&cwd),
                actual_path: cwd,
                session_count: agg.session_count,
                message_count: agg.message_count,
                last_modified: agg.last_modified,
                git_info: None,
                provider: Some(PROVIDER.to_string()),
                storage_type: None,
                custom_directory_label: None,
            }
        })
        .collect();

    projects.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
    Ok(projects)
}

/// Load the sessions for one Open Interpreter project (filtered by `cwd`).
pub fn load_sessions(
    project_path: &str,
    _exclude_sidechain: bool,
) -> Result<Vec<ClaudeSession>, String> {
    load_sessions_reporting(project_path, &ScanReport::default())
}

/// [`load_sessions`], recording in `report` what it could not read: a
/// rollout that cannot be read may belong to the project.
#[allow(clippy::unnecessary_wraps)] // Result kept to match the provider interface.
pub(crate) fn load_sessions_reporting(
    project_path: &str,
    report: &ScanReport,
) -> Result<Vec<ClaudeSession>, String> {
    let target_cwd = project_path.strip_prefix(SCHEME).unwrap_or(project_path);
    let mut sessions = Vec::new();

    for path in rollout_files(report) {
        if let Ok(Some(cwd)) = codex::extract_session_cwd(&path) {
            if cwd != target_cwd {
                continue;
            }
        }
        if let Some(info) = report.read(&path, codex::extract_session_info(&path)) {
            if info.cwd.as_deref().unwrap_or("unknown") != target_cwd {
                continue;
            }
            sessions.push(ClaudeSession {
                session_id: info.file_path.clone(),
                actual_session_id: info.session_id,
                file_path: info.file_path,
                project_name: Path::new(target_cwd)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
                message_count: info.message_count,
                first_message_time: info.first_message_time,
                last_message_time: info.last_message_time,
                last_modified: info.last_modified,
                has_tool_use: info.has_tool_use,
                has_errors: false,
                summary: info.summary,
                is_renamed: false,
                provider: Some(PROVIDER.to_string()),
                storage_type: None,
                entrypoint: None,
            });
        }
    }

    sessions.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
    Ok(sessions)
}

pub(crate) fn rollout_path(path: &str) -> Result<PathBuf, String> {
    validate_under_base(Path::new(path))
}

/// Open Interpreter and Codex share the rollout filename pattern. Only
/// probe the header of a changed file after validating the store.
pub(crate) fn watch_project(path: &Path) -> Option<String> {
    let base = home_dir()?;
    let relative = path.strip_prefix(&base).ok()?;
    if !relative.starts_with("sessions") && !relative.starts_with("archived_sessions") {
        return None;
    }
    let cwd = validate_under_base(path)
        .and_then(|file| codex::extract_session_cwd(&file))
        .ok()
        .flatten();
    Some(project_path_for(cwd.as_deref().unwrap_or("*")))
}

pub(crate) fn page(
    path: &str,
    offset: usize,
    limit: usize,
) -> Result<crate::models::MessagePage, String> {
    let mut page = codex::window::rollout_page(|| rollout_path(path), offset, limit)?;
    crate::commands::watcher::recent::viewed(path);
    for msg in &mut page.messages {
        msg.provider = Some(PROVIDER.to_string());
    }
    Ok(page)
}

pub(crate) fn offset(path: &str, uuid: &str) -> Result<Option<usize>, String> {
    codex::window::rollout_offset(|| rollout_path(path), uuid)
}

/// Load all messages from one Open Interpreter rollout file.
pub fn load_messages(session_path: &str) -> Result<Vec<ClaudeMessage>, String> {
    let path = Path::new(session_path);
    if !path.exists() {
        return Err(format!("Session file not found: {session_path}"));
    }
    let canonical = validate_under_base(path)?;
    let mut messages = codex::parse_rollout_file(&canonical)?;
    // The Codex parser tags messages "codex"; re-tag for this provider.
    for msg in &mut messages {
        msg.provider = Some(PROVIDER.to_string());
    }
    Ok(messages)
}

/// Search across all Open Interpreter rollouts.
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
    if query.is_empty() || limit == 0 {
        return Vec::new();
    }
    let query_lower = query.to_lowercase();
    let probe = codex::RolloutQuery::new(&query_lower);
    let mut results = Vec::new();

    // Probe a few files in parallel. Decode hits in walk order so a narrow
    // limit never changes which session wins or requires materializing the
    // remaining matching files.
    let candidates = |path: &PathBuf| {
        if !filters.has_project_filter() && !probe.may_match(path) {
            return None;
        }
        let cwd = codex::extract_session_cwd(path)
            .ok()
            .flatten()
            .unwrap_or_else(|| "unknown".to_string());
        let name = project_name_for(&cwd);
        let project = project_path_for(&cwd);
        if !filters.matches_project(Some(&project), Some(&name))
            || (filters.has_project_filter() && !probe.may_match(path))
        {
            return None;
        }
        Some((name, project))
    };
    for files in rollout_files(&ScanReport::default()).chunks(codex::SEARCH_BATCH) {
        let batch: Vec<_> = files.par_iter().map(candidates).collect();
        for (path, candidate) in files.iter().zip(batch) {
            let Some((name, project)) = candidate else {
                continue;
            };
            let Ok(messages) = load_messages(&path.to_string_lossy()) else {
                continue;
            };
            for mut msg in messages {
                if filters.matches_message(&msg)
                    && msg
                        .content
                        .as_ref()
                        .is_some_and(|c| codex::rollout_content_matches(c, &query_lower))
                {
                    msg.project_name = Some(name.clone());
                    msg.project_path = Some(project.clone());
                    results.push(msg);
                    if results.len() == limit {
                        return results;
                    }
                }
            }
        }
    }
    results
}

/// Confine `session_path` to the Open Interpreter session roots and confirm it
/// is a rollout file. Canonicalizes both sides.
fn validate_under_base(path: &Path) -> Result<PathBuf, String> {
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("Failed to resolve session path: {e}"))?;
    if !codex::is_rollout_jsonl(&canonical) {
        return Err(format!(
            "Not an Open Interpreter rollout file: {}",
            path.display()
        ));
    }
    let allowed: Vec<PathBuf> = session_dirs(&ScanReport::default())
        .into_iter()
        .filter_map(|d| d.canonicalize().ok())
        .collect();
    if allowed.is_empty() {
        return Err("Open Interpreter session directories not found".to_string());
    }
    if allowed.iter().any(|d| canonical.starts_with(d)) {
        Ok(canonical)
    } else {
        Err(format!(
            "Session path is outside Open Interpreter session directories: {}",
            path.display()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use serial_test::serial;
    use std::fs;
    use tempfile::TempDir;

    struct HomeGuard {
        original: Option<String>,
    }
    impl HomeGuard {
        fn set(path: &Path) -> Self {
            let original = std::env::var("INTERPRETER_HOME").ok();
            std::env::set_var("INTERPRETER_HOME", path);
            Self { original }
        }
    }
    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match self.original.as_ref() {
                Some(v) => std::env::set_var("INTERPRETER_HOME", v),
                None => std::env::remove_var("INTERPRETER_HOME"),
            }
        }
    }

    fn write_rollout(
        sessions_dir: &Path,
        filename: &str,
        id: &str,
        cwd: &str,
        prompt: &str,
    ) -> PathBuf {
        let path = sessions_dir.join(filename);
        let lines = [
            json!({ "type": "session_meta", "payload": { "id": id, "cwd": cwd } }),
            json!({
                "timestamp": "2026-02-21T10:00:00Z",
                "type": "response_item",
                "payload": {
                    "type": "message", "role": "user", "created_at": "2026-02-21T10:00:00Z",
                    "content": [{ "type": "input_text", "text": prompt }]
                }
            }),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, format!("{body}\n")).unwrap();
        path
    }

    #[test]
    #[serial]
    fn scan_load_and_retag_via_interpreter_home() {
        let _home = crate::test_utils::SandboxHome::new();
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = write_rollout(
            &sessions,
            "rollout-2026-02-21T10-00-00-uuid1.jsonl",
            "uuid1",
            "/Users/jack/proj",
            "why does LOGIN fail?",
        );
        let _guard = HomeGuard::set(tmp.path());

        // detect + base path
        let info = detect().unwrap();
        assert_eq!(info.id, "openinterpreter");
        assert!(info.is_available);

        // scan groups by cwd
        let projects = scan_projects().unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].provider.as_deref(), Some("openinterpreter"));
        let event =
            crate::commands::watcher::to_file_watch_event(&notify_debouncer_mini::DebouncedEvent {
                path: rollout,
                kind: notify_debouncer_mini::DebouncedEventKind::Any,
            })
            .unwrap();
        assert_eq!(event.project_path, projects[0].path);
        assert_eq!(projects[0].path, "openinterpreter:///Users/jack/proj");
        assert_eq!(projects[0].actual_path, "/Users/jack/proj");

        // load_sessions
        let sess = load_sessions("openinterpreter:///Users/jack/proj", false).unwrap();
        assert_eq!(sess.len(), 1);
        assert_eq!(sess[0].provider.as_deref(), Some("openinterpreter"));
        let file_path = sess[0].file_path.clone();

        // load_messages reuses the Codex parser but re-tags provider
        let msgs = load_messages(&file_path).unwrap();
        assert!(!msgs.is_empty());
        assert!(msgs
            .iter()
            .all(|m| m.provider.as_deref() == Some("openinterpreter")));
        let page = page(&file_path, 0, 1).unwrap();
        assert_eq!(page.total_count, msgs.len());
        assert_eq!(json!(page.messages[0]), json!(msgs[msgs.len() - 1]));
        assert_eq!(offset(&file_path, &page.messages[0].uuid).unwrap(), Some(0));
        assert!(codex::window::page(&file_path, 0, 1).is_err());
    }

    #[test]
    #[serial]
    fn load_messages_rejects_path_outside_base() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("sessions")).unwrap();
        let _guard = HomeGuard::set(tmp.path());

        // A rollout file outside the OI session roots must be rejected.
        let outside = TempDir::new().unwrap();
        let stray = write_rollout(outside.path(), "rollout-x.jsonl", "x", "/c", "hi");
        assert!(load_messages(&stray.to_string_lossy()).is_err());
        assert!(page(&stray.to_string_lossy(), 0, 1).is_err());
        assert!(offset(&stray.to_string_lossy(), "uuid").is_err());
    }

    #[test]
    #[serial]
    fn search_keeps_discovery_order_and_stops_decoding_at_the_limit() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("sessions");
        fs::create_dir_all(&dir).unwrap();
        for i in 0..25 {
            write_rollout(
                &dir,
                &format!("rollout-{i}.jsonl"),
                &format!("session-{i}"),
                "/work",
                "needle",
            );
        }
        let _guard = HomeGuard::set(tmp.path());
        let paths = rollout_files(&ScanReport::default());
        assert_eq!(paths.len(), 25);
        let first = paths[0].canonicalize().unwrap();
        let hits = search("needle", 1).unwrap();
        assert_eq!(hits.len(), 1);
        let root = dir.canonicalize().unwrap();
        let reads: Vec<_> = codex::FULL_READS
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.starts_with(&root))
            .cloned()
            .collect();
        assert_eq!(reads, [first]);
    }

    #[test]
    #[serial]
    fn search_keeps_fallback_tool_ids_and_generated_status_fragments() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("sessions");
        fs::create_dir_all(&dir).unwrap();
        let path = write_rollout(
            &dir,
            "rollout-generated.jsonl",
            "visible",
            "/work",
            "something else",
        );
        let mut body = fs::read_to_string(&path).unwrap();
        for row in [
            json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"example","input":"arg"}}),
            json!({"type":"event_msg","payload":{"type":"turn_aborted","reason":"cancelled","turn_id":"42"}}),
        ] {
            body.push_str(&row.to_string());
            body.push('\n');
        }
        fs::write(&path, body).unwrap();
        let _guard = HomeGuard::set(tmp.path());
        let full = load_messages(path.to_str().unwrap()).unwrap();
        for q in ["codex-2", "cancelled,"] {
            let row = full
                .iter()
                .find(|m| {
                    m.content
                        .as_ref()
                        .is_some_and(|c| codex::rollout_content_matches(c, q))
                })
                .unwrap();
            let hits = search(q, 10).unwrap();
            assert_eq!(hits.len(), 1, "{q}");
            assert_eq!(hits[0].uuid, row.uuid);
        }
    }

    #[test]
    #[serial]
    fn search_skips_non_matches_and_keeps_rendered_content() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("sessions");
        fs::create_dir_all(&dir).unwrap();
        let path = write_rollout(
            &dir,
            "rollout-search.jsonl",
            "visible",
            "/work",
            "\u{212a}orea",
        )
        .canonicalize()
        .unwrap();
        let mut body = fs::read_to_string(&path).unwrap();
        for row in [
            json!({"type":"response_item","payload":{"type":"message","role":"developer",
                "content":[{"type":"input_text","text":"system marker"}]}}),
            json!({"type":"response_item","payload":{"type":"local_shell_call","call_id":"one",
                "action":{"command":["printf","한글"]}}}),
            json!({"type":"compacted","payload":{}}),
        ] {
            body.push_str(&row.to_string());
            body.push('\n');
        }
        fs::write(&path, body).unwrap();
        let _guard = HomeGuard::set(tmp.path());
        let mut loaded = load_messages(path.to_str().unwrap()).unwrap();
        for row in &mut loaded {
            row.project_name = Some("work".into());
            row.project_path = Some("openinterpreter:///work".into());
        }
        let reads = || {
            codex::FULL_READS
                .lock()
                .unwrap()
                .iter()
                .filter(|p| **p == path)
                .count()
        };
        let before = reads();
        assert!(search("unmatched-query", 100).unwrap().is_empty());
        assert_eq!(reads(), before);
        for q in [
            "korea",
            "system marker",
            "printf 한글",
            "bash",
            "tool_use",
            "conversation compacted",
        ] {
            let expected: Vec<_> = loaded
                .iter()
                .filter(|m| {
                    m.content
                        .as_ref()
                        .is_some_and(|c| codex::rollout_content_matches(c, q))
                })
                .collect();
            assert_eq!(expected.len(), 1, "{q}");
            assert_eq!(json!(search(q, 100).unwrap()), json!(expected), "{q}");
        }
    }

    #[test]
    #[serial]
    fn search_hits_carry_scanned_project_path_for_same_named_cwds() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        write_rollout(
            &sessions,
            "rollout-2026-02-21T10-00-00-a.jsonl",
            "a",
            "/work/client-a/app",
            "needle a",
        );
        write_rollout(
            &sessions,
            "rollout-2026-02-21T10-00-01-b.jsonl",
            "b",
            "/work/client-b/app",
            "needle b",
        );
        let _guard = HomeGuard::set(tmp.path());

        let projects = scan_projects().unwrap();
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

        let hits = search("needle", 10).unwrap();
        assert_eq!(hits.len(), 2);
        for hit in &hits {
            let text = hit.content.as_ref().unwrap().to_string();
            let expected = if text.contains("needle a") { &a } else { &b };
            assert_eq!(hit.project_path.as_ref(), Some(expected));
            assert_eq!(hit.project_name.as_deref(), Some("app"));
        }
    }
}
