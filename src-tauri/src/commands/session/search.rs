//! Session search functions

use super::index_cache::IndexCache;
use crate::commands::stats::session_files::{self, FileVersion};
use crate::models::{ClaudeMessage, RawLogEntry};
use aho_corasick::AhoCorasick;
use chrono::{DateTime, Utc};
use memmap2::Mmap;
use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

/// Initial buffer capacity for JSON parsing (4KB covers most messages)
const PARSE_BUFFER_INITIAL_CAPACITY: usize = 4096;

/// LRU cache capacity — distinct (`claude_path`, query) pairs.
const SEARCH_CACHE_CAPACITY: usize = 64;

// A query matching long tool outputs must not pin a copy of every payload.
// Bound both hit count and estimated retained bytes across *all* queries.
const MAX_CACHED_MATCHES_PER_QUERY: usize = 10_000;
const MAX_CACHED_SEARCH_BYTES: usize = 32 * 1024 * 1024;

static ERROR_MATCHER: LazyLock<AhoCorasick> = LazyLock::new(|| build_matcher("error"));
static SEARCH_CACHE: LazyLock<Mutex<IndexCache<u64, CachedQuerySearch>>> = LazyLock::new(|| {
    Mutex::new(IndexCache::new(
        SEARCH_CACHE_CAPACITY,
        MAX_CACHED_SEARCH_BYTES,
    ))
});

/// No content, tool inputs, or result bodies. The original generated ID and
/// date must survive re-reading records without an explicit UUID/timestamp.
struct SearchHit {
    range: (usize, usize),
    uuid: String,
    session_id: String,
    timestamp: String,
    message_type: String,
    tool_calls: bool,
    errors: OnceLock<bool>,
    file_changes: bool,
}

impl SearchHit {
    fn new(range: (usize, usize), message: ClaudeMessage, check_errors: bool) -> Self {
        Self {
            range,
            tool_calls: has_tool_calls(&message),
            errors: if check_errors {
                OnceLock::from(has_errors(&message))
            } else {
                OnceLock::new()
            },
            file_changes: has_file_changes(&message),
            uuid: message.uuid,
            session_id: message.session_id,
            timestamp: message.timestamp,
            message_type: message.message_type,
        }
    }

    fn string_bytes(&self) -> usize {
        self.uuid.capacity()
            + self.session_id.capacity()
            + self.timestamp.capacity()
            + self.message_type.capacity()
    }
}

struct FileMatches {
    version: Option<FileVersion>,
    hits: Vec<SearchHit>,
    bytes: usize,
}

type MatchMap = HashMap<PathBuf, Arc<FileMatches>>;
struct CachedQuerySearch {
    files: MatchMap,
    bytes: usize,
}

impl CachedQuerySearch {
    fn new(files: MatchMap) -> Self {
        let bytes = files.capacity() * size_of::<(PathBuf, Arc<FileMatches>)>()
            + files
                .iter()
                .map(|(path, file)| path.capacity() + file.bytes)
                .sum::<usize>();
        Self { files, bytes }
    }
}

/// Explicitly invalidate rewrites, including those on filesystems with
/// coarse timestamp resolution. Removing hits can only lower the estimate.
pub fn evict_file_from_search_cache(path: &Path) {
    let Ok(mut cache) = SEARCH_CACHE.lock() else {
        return;
    };
    let canonical = path.canonicalize().ok();
    for entry in cache.values_mut() {
        entry.files.remove(path);
        if let Some(ref canonical) = canonical {
            entry.files.remove(canonical);
        }
    }
}

fn cache_key(claude_path: &str, query: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    claude_path.hash(&mut hasher);
    query.to_ascii_lowercase().hash(&mut hasher);
    hasher.finish()
}

/// Recursively search for a query within a `serde_json::Value` using aho-corasick.
/// Case-insensitive matching without per-string heap allocation from `.to_lowercase()`.
#[inline]
fn search_in_value(value: &serde_json::Value, matcher: &AhoCorasick) -> bool {
    match value {
        serde_json::Value::String(s) => matcher.is_match(s),
        serde_json::Value::Array(arr) => arr.iter().any(|item| search_in_value(item, matcher)),
        serde_json::Value::Object(obj) => obj.values().any(|val| search_in_value(val, matcher)),
        _ => false,
    }
}

/// Build an aho-corasick matcher for case-insensitive single-pattern search.
/// Uses ASCII case-insensitive mode (sufficient for most search queries).
fn build_matcher(query: &str) -> AhoCorasick {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([query])
        .expect("single-pattern AhoCorasick build should never fail")
}

/// Whether raw-line prefiltering is sound for `query`.
///
/// A parsed JSON string is made of bytes copied verbatim from the raw line
/// plus characters produced by escapes. The two-character escapes only ever
/// produce `"`, `\`, `/` or control characters, so a query free of those
/// characters can only match a parsed string if it also matches the raw
/// bytes — provided no `\uXXXX` escape produces something else (see
/// [`unicode_escapes_only_produce_controls`]).
fn raw_prefilter_is_sound(query: &str) -> bool {
    !query
        .bytes()
        .any(|b| b == b'"' || b == b'\\' || b == b'/' || b < 0x20)
}

/// True when every `\u` in the raw line is followed by `00[01]X`, i.e. every
/// `\uXXXX` escape decodes to a control character (`< U+0020`), which a
/// prefilter-eligible query never contains. Searching for the byte pair `\u`
/// over-approximates the real escapes (`\\u...` is a literal backslash), which
/// only makes the check more conservative. Common case: ANSI colour codes in
/// command output, stored as `\u001b`.
fn unicode_escapes_only_produce_controls(raw: &[u8]) -> bool {
    memchr::memmem::find_iter(raw, b"\\u").all(|pos| {
        matches!(
            raw.get(pos + 2..pos + 6),
            Some([b'0', b'0', b'0' | b'1', last]) if last.is_ascii_hexdigit()
        )
    })
}

/// Cheap pre-parse check: `false` only when the line provably cannot match.
/// False positives (a key name, an unsearched field) fall through to the
/// exact check after parsing.
#[inline]
fn raw_line_may_match(raw: &[u8], matcher: &AhoCorasick) -> bool {
    matcher.is_match(raw) || !unicode_escapes_only_produce_controls(raw)
}

/// Project identity is common to all lines, including nested subagents.
fn project_for_file(file_path: &Path, projects_path: &Path) -> (Option<String>, Option<String>) {
    let dir = file_path
        .strip_prefix(projects_path)
        .ok()
        .and_then(|relative| relative.parent())
        .and_then(|parent| parent.components().next())
        .map(|name| projects_path.join(name.as_os_str()));
    let name = dir
        .as_deref()
        .and_then(Path::file_name)
        .map(|s| s.to_string_lossy().into_owned());
    (dir.map(|p| p.to_string_lossy().into_owned()), name)
}

/// The scanner and the final page decoder use the same mapping, including
/// queued prompts and the legacy treatment of null tool results (#394).
fn decode_match(
    raw: &mut [u8],
    matcher: &AhoCorasick,
    missing_id: impl FnOnce() -> String,
) -> Option<ClaudeMessage> {
    let mut entry: RawLogEntry = simd_json::serde::from_slice(raw).ok()?;
    entry.promote_queued_prompt();
    if !matches!(entry.message_type.as_str(), "user" | "assistant") {
        return None;
    }
    let message = entry.message?;
    if !(search_in_value(&message.content, matcher)
        || entry
            .tool_use_result
            .as_ref()
            .is_some_and(|v| search_in_value(v, matcher))
        || entry
            .tool_use
            .as_ref()
            .is_some_and(|v| search_in_value(v, matcher)))
    {
        return None;
    }
    Some(ClaudeMessage {
        uuid: entry.uuid.unwrap_or_else(missing_id),
        parent_uuid: entry.parent_uuid,
        session_id: entry
            .session_id
            .unwrap_or_else(|| "unknown-session".to_string()),
        timestamp: entry.timestamp.unwrap_or_else(|| Utc::now().to_rfc3339()),
        message_type: entry.message_type,
        content: Some(message.content),
        tool_use: entry.tool_use,
        tool_use_result: entry.tool_use_result.filter(|value| !value.is_null()),
        is_sidechain: entry.is_sidechain,
        usage: message.usage,
        role: Some(message.role),
        model: message.model,
        stop_reason: message.stop_reason,
        cost_usd: entry.cost_usd,
        duration_ms: entry.duration_ms,
        message_id: message.id,
        ..Default::default()
    })
}

/// Collect offsets for the entire query so changes of filters and page size
/// can reuse the scan. A failed open is never cached as an empty result.
#[allow(unsafe_code)]
fn search_in_file(
    file_path: &Path,
    root: &Path,
    matcher: &AhoCorasick,
    prefilter_raw_lines: bool,
    check_errors: bool,
) -> Option<Arc<FileMatches>> {
    let (file, meta) = session_files::open_session_file(file_path, root).ok()?;
    let version = FileVersion::opened(&file, &meta);
    // SAFETY: short-lived read-only mapping of an append-only transcript.
    let data = unsafe { Mmap::map(&file) }.ok()?;
    let mut buffer = Vec::with_capacity(PARSE_BUFFER_INITIAL_CAPACITY);
    let mut hits = Vec::new();
    let mut start = 0;
    for end in memchr::memchr_iter(b'\n', &data).chain([data.len()]) {
        let raw = &data[start..end];
        if !raw.is_empty() && (!prefilter_raw_lines || raw_line_may_match(raw, matcher)) {
            buffer.clear();
            buffer.extend_from_slice(raw);
            if let Some(message) = decode_match(&mut buffer, matcher, || {
                super::load::derived_message_id(file_path, start, raw)
            }) {
                hits.push(SearchHit::new((start, end), message, check_errors));
            }
        }
        start = end + 1;
    }
    let bytes = size_of::<FileMatches>()
        + hits.capacity() * size_of::<SearchHit>()
        + hits.iter().map(SearchHit::string_bytes).sum::<usize>();
    Some(Arc::new(FileMatches {
        version,
        hits,
        bytes,
    }))
}

/// Reopen through the validated reader even on a cache hit. A changed
/// version or bad range triggers a fresh search, never a stale payload.
#[allow(unsafe_code)]
fn visit_selected<'a>(
    path: &Path,
    root: &Path,
    projects_path: &Path,
    matcher: &AhoCorasick,
    version: Option<FileVersion>,
    selected: impl IntoIterator<Item = (usize, &'a SearchHit)>,
    mut visit: impl FnMut(usize, ClaudeMessage),
) -> Option<()> {
    let (file, meta) = session_files::open_session_file(path, root).ok()?;
    if FileVersion::opened(&file, &meta) != version {
        return None;
    }
    // SAFETY: regular append-only transcript, mapped for this page only.
    let data = unsafe { Mmap::map(&file) }.ok()?;
    let (project_path, project_name) = project_for_file(path, projects_path);
    let mut buffer = Vec::with_capacity(PARSE_BUFFER_INITIAL_CAPACITY);
    for (slot, hit) in selected {
        buffer.clear();
        buffer.extend_from_slice(data.get(hit.range.0..hit.range.1)?);
        let mut message = decode_match(&mut buffer, matcher, || hit.uuid.clone())?;
        message.timestamp.clone_from(&hit.timestamp);
        message.project_path.clone_from(&project_path);
        message.project_name.clone_from(&project_name);
        visit(slot, message);
    }
    Some(())
}

/// Default limit for search results
const DEFAULT_SEARCH_LIMIT: usize = 100;

fn has_tool_calls(message: &ClaudeMessage) -> bool {
    message.tool_use.is_some()
        || message.tool_use_result.is_some()
        || message
            .content
            .as_ref()
            .and_then(serde_json::Value::as_array)
            .map(|arr| {
                arr.iter().any(|item| {
                    item.get("type").and_then(serde_json::Value::as_str) == Some("tool_use")
                        || item.get("type").and_then(serde_json::Value::as_str)
                            == Some("tool_result")
                })
            })
            .unwrap_or(false)
}

fn has_errors(message: &ClaudeMessage) -> bool {
    message.message_type == "error"
        || message.level.as_deref() == Some("error")
        || message
            .stop_reason_system
            .as_deref()
            .map(|s| ERROR_MATCHER.is_match(s))
            .unwrap_or(false)
        || message
            .content
            .as_ref()
            .map(|v| search_in_value(v, &ERROR_MATCHER))
            .unwrap_or(false)
}

fn has_file_changes(message: &ClaudeMessage) -> bool {
    let Some(content) = message
        .content
        .as_ref()
        .and_then(serde_json::Value::as_array)
    else {
        return false;
    };

    content.iter().any(|item| {
        if item.get("type").and_then(serde_json::Value::as_str) != Some("tool_use") {
            return false;
        }

        matches!(
            item.get("name").and_then(serde_json::Value::as_str),
            Some("Write" | "Edit" | "MultiEdit" | "NotebookEdit")
        )
    })
}

fn parse_filter_date(value: &serde_json::Value) -> Option<DateTime<Utc>> {
    value.as_str().and_then(|s| {
        DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|dt| dt.with_timezone(&Utc))
    })
}

fn filter_value_to_string(value: &serde_json::Value) -> String {
    value
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| value.to_string())
}

pub(crate) fn validate_search_filters(filters: &serde_json::Value) -> Result<(), String> {
    let Some(obj) = filters.as_object() else {
        return Ok(());
    };

    match obj.get("sessionIds") {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::Array(ids)) if ids.iter().all(serde_json::Value::is_string) => {}
        Some(other) => {
            return Err(format!(
                "Invalid sessionIds filter: expected an array of strings, got {other}"
            ));
        }
    }

    let Some(date_range) = obj.get("dateRange").and_then(serde_json::Value::as_array) else {
        return Ok(());
    };

    if date_range.len() != 2 {
        return Err(format!(
            "Invalid dateRange filter: expected [start, end], got {} item(s)",
            date_range.len()
        ));
    }

    let start_raw = filter_value_to_string(&date_range[0]);
    let end_raw = filter_value_to_string(&date_range[1]);

    let Some(start_at) = parse_filter_date(&date_range[0]) else {
        return Err(format!(
            "Invalid dateRange start: {start_raw} (expected RFC3339 datetime)"
        ));
    };
    let Some(end_at) = parse_filter_date(&date_range[1]) else {
        return Err(format!(
            "Invalid dateRange end: {end_raw} (expected RFC3339 datetime)"
        ));
    };

    if start_at > end_at {
        return Err(format!(
            "Invalid dateRange filter: start ({start_raw}) is after end ({end_raw})"
        ));
    }

    Ok(())
}

/// String members of a filter array (`projects`, `projectPaths`,
/// `sessionIds`), or `None` when the key is absent or selects nothing — an
/// empty selection means "no restriction", not "match nothing".
fn selected_strings<'a>(
    obj: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<HashSet<&'a str>> {
    let selected: HashSet<&str> = obj
        .get(key)?
        .as_array()?
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    (!selected.is_empty()).then_some(selected)
}

/// Comparison key for a `projectPaths` entry or a message's `project_path`.
///
/// The identity stays opaque (a path or a provider URI such as `codex:///…`),
/// but on Windows one directory has several spellings: `\` and `/` both
/// separate components, letter case is not significant, and a canonicalized
/// path carries a `\\?\` (or `\\?\UNC\`) verbatim prefix. The key folds those
/// so a selected path matches however it was spelled. Elsewhere `\` is an
/// ordinary filename character and case is significant, so the identity is
/// its own key.
pub(crate) fn project_path_key(path: &str) -> Cow<'_, str> {
    project_path_key_for(path, cfg!(windows))
}

fn project_path_key_for(path: &str, windows: bool) -> Cow<'_, str> {
    if !windows {
        return Cow::Borrowed(path);
    }
    let (prefix, rest) = match path.strip_prefix(r"\\?\UNC\") {
        Some(unc) => ("//", unc),
        None => ("", path.strip_prefix(r"\\?\").unwrap_or(path)),
    };
    Cow::Owned(format!(
        "{prefix}{}",
        rest.replace('\\', "/").to_lowercase()
    ))
}

/// The `projectPaths` filter as comparison keys (`project_path_key`).
fn selected_project_path_keys(
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Option<HashSet<Cow<'_, str>>> {
    selected_strings(obj, "projectPaths")
        .map(|paths| paths.into_iter().map(project_path_key).collect())
}

/// The `dateRange` filter: absent (or not a two-item array, which validation
/// rejects), a parsed range, or a two-item range that does not parse — which
/// rejects every message.
#[derive(Clone, Copy)]
enum DateRangeFilter {
    Any,
    Within(DateTime<Utc>, DateTime<Utc>),
    RejectAll,
}

/// Search filters parsed once per request instead of once per message.
pub(crate) struct SearchFilters<'a> {
    message_type: Option<&'a str>,
    projects: Option<HashSet<&'a str>>,
    project_paths: Option<HashSet<Cow<'a, str>>>,
    session_ids: Option<HashSet<&'a str>>,
    has_tool_calls: Option<bool>,
    has_errors: Option<bool>,
    has_file_changes: Option<bool>,
    date_range: DateRangeFilter,
}

impl<'a> SearchFilters<'a> {
    pub(crate) fn parse(filters: &'a serde_json::Value) -> Self {
        let Some(obj) = filters.as_object() else {
            return Self {
                message_type: None,
                projects: None,
                project_paths: None,
                session_ids: None,
                has_tool_calls: None,
                has_errors: None,
                has_file_changes: None,
                date_range: DateRangeFilter::Any,
            };
        };
        let flag = |key: &str| obj.get(key).and_then(serde_json::Value::as_bool);

        Self {
            message_type: obj
                .get("messageType")
                .and_then(serde_json::Value::as_str)
                .filter(|message_type| *message_type != "all"),
            projects: selected_strings(obj, "projects"),
            project_paths: selected_project_path_keys(obj),
            session_ids: selected_strings(obj, "sessionIds"),
            has_tool_calls: flag("hasToolCalls"),
            has_errors: flag("hasErrors"),
            has_file_changes: flag("hasFileChanges"),
            date_range: obj
                .get("dateRange")
                .and_then(serde_json::Value::as_array)
                .filter(|range| range.len() == 2)
                .map_or(DateRangeFilter::Any, |range| {
                    match (parse_filter_date(&range[0]), parse_filter_date(&range[1])) {
                        (Some(start_at), Some(end_at)) => DateRangeFilter::Within(start_at, end_at),
                        _ => DateRangeFilter::RejectAll,
                    }
                }),
        }
    }

    pub(crate) fn unrestricted() -> Self {
        Self::parse(&serde_json::Value::Null)
    }

    /// Preflight only when the provider already knows the exact message
    /// session id. Some file names and database locators differ from it.
    pub(crate) fn matches_session(&self, session_id: &str) -> bool {
        self.session_ids
            .as_ref()
            .is_none_or(|ids| ids.contains(session_id))
    }

    /// True when no filter is set, so every hit is in scope.
    pub(crate) fn is_unrestricted(&self) -> bool {
        self.message_type.is_none()
            && !self.has_project_filter()
            && self.session_ids.is_none()
            && self.has_tool_calls.is_none()
            && self.has_errors.is_none()
            && self.has_file_changes.is_none()
            && matches!(self.date_range, DateRangeFilter::Any)
    }

    pub(crate) fn has_project_filter(&self) -> bool {
        self.projects.is_some() || self.project_paths.is_some()
    }

    pub(crate) fn matches_project(&self, path: Option<&str>, name: Option<&str>) -> bool {
        // Paths are exact up to `project_path_key`'s platform normalization.
        if let Some(paths) = &self.project_paths {
            if !path.is_some_and(|path| paths.contains(project_path_key(path).as_ref())) {
                return false;
            }
        }
        if let Some(projects) = &self.projects {
            if !name.is_some_and(|name| projects.contains(name)) {
                return false;
            }
        }
        true
    }

    pub(crate) fn matches(&self, message: &ClaudeMessage) -> bool {
        self.matches_project(
            message.project_path.as_deref(),
            message.project_name.as_deref(),
        ) && self.matches_message(message)
    }

    /// Message-specific criteria, for callers that already checked the project.
    pub(crate) fn matches_message(&self, message: &ClaudeMessage) -> bool {
        self.matches_session(&message.session_id) && self.matches_message_fields(message)
    }

    /// For logs whose final session ID can arrive after the last message.
    /// Callers must apply `matches_session` before publishing any of these hits.
    pub(crate) fn matches_message_fields(&self, message: &ClaudeMessage) -> bool {
        self.matches_metadata(&message.message_type, &message.timestamp)
            && self
                .has_tool_calls
                .is_none_or(|flag| flag == has_tool_calls(message))
            && self
                .has_errors
                .is_none_or(|flag| flag == has_errors(message))
            && self
                .has_file_changes
                .is_none_or(|flag| flag == has_file_changes(message))
    }

    fn matches_hit(&self, hit: &SearchHit) -> bool {
        self.matches_session(&hit.session_id)
            && self.matches_metadata(&hit.message_type, &hit.timestamp)
            && self
                .has_tool_calls
                .is_none_or(|flag| flag == hit.tool_calls)
            && self
                .has_errors
                .is_none_or(|flag| hit.errors.get() == Some(&flag))
            && self
                .has_file_changes
                .is_none_or(|flag| flag == hit.file_changes)
    }

    fn matches_metadata(&self, message_type: &str, timestamp: &str) -> bool {
        if self.message_type.is_some_and(|kind| kind != message_type) {
            return false;
        }

        match self.date_range {
            DateRangeFilter::Any => {}
            DateRangeFilter::Within(start_at, end_at) => {
                let message_ts = DateTime::parse_from_rfc3339(timestamp)
                    .ok()
                    .map(|dt| dt.with_timezone(&Utc));
                match message_ts {
                    Some(ts) if ts >= start_at && ts <= end_at => {}
                    _ => return false,
                }
            }
            DateRangeFilter::RejectAll => return false,
        }

        true
    }
}

pub fn apply_search_filters(
    messages: Vec<ClaudeMessage>,
    filters: &serde_json::Value,
) -> Vec<ClaudeMessage> {
    let filters = SearchFilters::parse(filters);
    messages
        .into_iter()
        .filter(|message| filters.matches(message))
        .collect()
}

/// Which part of `<claude_path>/projects` a search walks.
enum WalkScope {
    /// Every project directory (no `projects` or `projectPaths` filter).
    All,
    /// Only these project directories, in the same order the full walk would
    /// visit them.
    Projects(Vec<PathBuf>),
}

/// A `projects` filter entry usable as a single directory name: anything
/// that could escape `projects/` (separators, `.`, `..`) is ignored.
fn is_valid_project_dir_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\'])
}

/// Resolve the walk scope from the `projects` and `projectPaths` filters.
///
/// Every message's `project_name`/`project_path` is the top-level
/// `projects/<dir>` its file sits under (nested files such as
/// `<session>/subagents/*.jsonl` included), so only files under a selected
/// directory can pass either filter: walking just those directories yields
/// the same results. A path is matched as `search_in_file` derives it
/// (`projects_path.join(<dir>)`), compared by `project_path_key`; when both
/// filters are present a directory must satisfy both, as the serve-time
/// filter requires.
///
/// Project directories are taken from `read_dir` order (the order `WalkDir`
/// itself uses), so the scoped file list is an in-order subsequence of the
/// full walk. Symlinked entries are skipped because the full walk does not
/// follow them either.
fn resolve_walk_scope(projects_path: &Path, filters: &serde_json::Value) -> WalkScope {
    let obj = filters.as_object();
    let names = obj.and_then(|obj| selected_strings(obj, "projects"));
    let paths = obj.and_then(selected_project_path_keys);
    if names.is_none() && paths.is_none() {
        return WalkScope::All;
    }
    let names: Option<HashSet<&str>> = names.map(|names| {
        names
            .into_iter()
            .filter(|name| is_valid_project_dir_name(name))
            .collect()
    });

    let roots = fs::read_dir(projects_path)
        .map(|entries| {
            entries
                .filter_map(std::result::Result::ok)
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .filter(|entry| {
                    names.as_ref().is_none_or(|names| {
                        entry
                            .file_name()
                            .to_str()
                            .is_some_and(|name| names.contains(name))
                    })
                })
                .map(|entry| entry.path())
                .filter(|path| {
                    paths.as_ref().is_none_or(|paths| {
                        paths.contains(project_path_key(&path.to_string_lossy()).as_ref())
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    WalkScope::Projects(roots)
}

/// Session files under each walk root, in walk order: regular files only,
/// no symlink followed (`session_files::regular_session_files`).
fn collect_session_files(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots
        .iter()
        .flat_map(|root| session_files::regular_session_files(root))
        .collect()
}

/// Store this walk's per-file matches for `key`.
///
/// An unscoped walk saw every file, so it replaces the entry (dropping
/// deleted files). A scoped walk only saw its project directories: it
/// replaces just the entries under those roots, keeping every other
/// project's cached matches for the next search.
fn store_walk_matches(key: u64, scope: &WalkScope, mut walked: MatchMap) {
    let Ok(mut cache) = SEARCH_CACHE.lock() else {
        return;
    };
    if let WalkScope::Projects(roots) = scope {
        if let Some(entry) = cache.get(&key) {
            walked.extend(
                entry
                    .files
                    .iter()
                    .filter(|(path, _)| !roots.iter().any(|root| path.starts_with(root)))
                    .map(|(path, matches)| (path.clone(), matches.clone())),
            );
        }
    }
    if walked.values().map(|file| file.hits.len()).sum::<usize>() > MAX_CACHED_MATCHES_PER_QUERY {
        return;
    }
    let entry = CachedQuerySearch::new(walked);
    let bytes = entry.bytes;
    cache.put(key, entry, bytes);
}

/// Search messages across a Claude storage directory.
///
/// Walks and scans every session file synchronously, so it runs on the blocking
/// pool. Search is the one command a user is most likely to fire repeatedly,
/// and holding the runtime meant each keystroke-triggered search froze
/// everything else until it finished.
#[tauri::command]
pub async fn search_messages(
    claude_path: String,
    query: String,
    filters: serde_json::Value,
    limit: Option<usize>,
) -> Result<Vec<ClaudeMessage>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        search_messages_blocking(claude_path, query, filters, limit)
    })
    .await
    .map_err(|e| format!("Task join error: {e}"))?
}

/// The search itself. Separate from the command so the body stays at one indent
/// level and the wrapper above is the only thing that had to change.
fn search_messages_blocking(
    claude_path: String,
    query: String,
    filters: serde_json::Value,
    limit: Option<usize>,
) -> Result<Vec<ClaudeMessage>, String> {
    let max_results = limit.unwrap_or(DEFAULT_SEARCH_LIMIT);
    validate_search_filters(&filters)?;
    if max_results == 0 {
        return Ok(Vec::new());
    }

    // Empty is the default root, never a path relative to the working
    // directory (#693).
    let Some(claude_base) = crate::providers::claude::base_path_or_default(&claude_path) else {
        return Ok(vec![]);
    };
    let projects_path = claude_base.join("projects");
    if !projects_path.exists() {
        return Ok(vec![]);
    }

    // Regular files only, no symlink followed (`session_files`): a linked
    // `*.jsonl` entry would be read wherever it points, and a FIFO named
    // like a session would block the search. Each is read inside the
    // `projects/` folder, resolved before the walk.
    let Ok(root) = fs::canonicalize(&projects_path) else {
        return Ok(vec![]);
    };
    let scope = resolve_walk_scope(&projects_path, &filters);
    let file_paths = match &scope {
        WalkScope::All => collect_session_files(std::slice::from_ref(&projects_path)),
        WalkScope::Projects(roots) => collect_session_files(roots),
    };
    let key = cache_key(&claude_path, &query);
    let matcher = build_matcher(&query);
    let prefilter_raw_lines = raw_prefilter_is_sound(&query);
    let search_filters = SearchFilters::parse(&filters);
    let prompt_matches = super::prompt_history::load(&claude_base)
        .search(&projects_path, |text| matcher.is_match(text));

    // A writer can append between selection and reading the winning lines.
    // Retry once, reusing the unaffected files. Do not loop for a busy log.
    let mut retried = false;
    loop {
        let versions: Vec<_> = file_paths
            .iter()
            .map(|path| FileVersion::at(path))
            .collect();
        let mut per_file: Vec<Option<Arc<FileMatches>>> = {
            let mut cache = SEARCH_CACHE.lock().ok();
            let cached = cache.as_mut().and_then(|cache| cache.get(&key));
            file_paths
                .iter()
                .zip(versions)
                .map(|(path, version)| {
                    let entry = cached?.files.get(path)?;
                    (entry.version == Some(version?)).then(|| entry.clone())
                })
                .collect()
        };
        per_file
            .par_iter_mut()
            .zip(&file_paths)
            .for_each(|(entry, path)| {
                let check_errors = search_filters.has_errors.is_some();
                // Looking for "error" traverses the whole body, even if the
                // query matched its first word. Only pay for that on demand.
                // If the filter was just enabled, revisit matching rows only.
                if let Some(file) = entry.as_ref() {
                    if !check_errors || file.hits.iter().all(|hit| hit.errors.get().is_some()) {
                        return;
                    }
                    if visit_selected(
                        path,
                        &root,
                        &projects_path,
                        &matcher,
                        file.version,
                        file.hits
                            .iter()
                            .enumerate()
                            .filter(|(_, hit)| hit.errors.get().is_none()),
                        |i, message| {
                            let _ = file.hits[i].errors.set(has_errors(&message));
                        },
                    )
                    .is_some()
                    {
                        return;
                    }
                }
                #[cfg(test)]
                note_scan(path);
                *entry = search_in_file(path, &root, &matcher, prefilter_raw_lines, check_errors);
            });

        // Keep walk order as the tie breaker, prompt history last (#764).
        // Select only references. No message body is retained by the cache.
        let mut selected = Vec::new();
        for (i, file) in per_file.iter().enumerate() {
            let Some(file) = file else { continue };
            if file.hits.is_empty() {
                continue;
            }
            let (path, name) = project_for_file(&file_paths[i], &projects_path);
            if !search_filters.matches_project(path.as_deref(), name.as_deref()) {
                continue;
            }
            for (j, hit) in file.hits.iter().enumerate() {
                if search_filters.matches_hit(hit) {
                    selected.push((i, j, hit.timestamp.as_str()));
                }
            }
        }
        for (j, message) in prompt_matches.iter().enumerate() {
            if search_filters.matches(message) {
                selected.push((file_paths.len(), j, message.timestamp.as_str()));
            }
        }
        let newest_first = |a: &(usize, usize, &str), b: &(usize, usize, &str)| {
            b.2.cmp(a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1))
        };
        if selected.len() > max_results {
            selected.select_nth_unstable_by(max_results, newest_first);
            selected.truncate(max_results);
        }
        selected.sort_unstable_by(newest_first);
        let mut results: Vec<_> = std::iter::repeat_with(|| None)
            .take(selected.len())
            .collect();
        let mut by_file: HashMap<usize, Vec<_>> = HashMap::new();
        for (slot, (i, j, _)) in selected.into_iter().enumerate() {
            if i == file_paths.len() {
                results[slot] = Some(prompt_matches[j].clone());
            } else if let Some(file) = &per_file[i] {
                by_file.entry(i).or_default().push((slot, &file.hits[j]));
            }
        }
        let mut changed = false;
        for (i, hits) in by_file {
            let Some(file) = &per_file[i] else { continue };
            if visit_selected(
                &file_paths[i],
                &root,
                &projects_path,
                &matcher,
                file.version,
                hits,
                |slot, message| results[slot] = Some(message),
            )
            .is_none()
            {
                changed = true;
            }
        }

        if per_file
            .iter()
            .flatten()
            .map(|file| file.hits.len())
            .sum::<usize>()
            <= MAX_CACHED_MATCHES_PER_QUERY
        {
            let walked = file_paths
                .iter()
                .zip(per_file)
                .filter_map(|(path, entry)| {
                    let file = entry?;
                    file.version?;
                    Some((path.clone(), file))
                })
                .collect();
            store_walk_matches(key, &scope, walked);
        }
        if !changed || retried {
            return Ok(results.into_iter().flatten().collect());
        }
        retried = true;
    }
}

/// Number of `search_in_file` scans recorded for `path`. Test-only cache-hit
/// observability, mirroring `stats::cache::test_build_count`.
#[cfg(test)]
fn note_scan(path: &std::path::Path) {
    if let Ok(mut counts) = scan_counts().lock() {
        *counts.entry(path.to_path_buf()).or_insert(0) += 1;
    }
}

#[cfg(test)]
fn test_scan_count(path: &std::path::Path) -> u64 {
    scan_counts()
        .lock()
        .map(|counts| counts.get(path).copied().unwrap_or(0))
        .unwrap_or(0)
}

#[cfg(test)]
fn scan_counts() -> &'static Mutex<std::collections::HashMap<PathBuf, u64>> {
    static SCAN_COUNTS: std::sync::OnceLock<Mutex<std::collections::HashMap<PathBuf, u64>>> =
        std::sync::OnceLock::new();
    SCAN_COUNTS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Drop every cached entry so the next search is a cold scan (test-only).
#[cfg(test)]
fn clear_search_cache_for_test() {
    if let Ok(mut cache) = SEARCH_CACHE.lock() {
        cache.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use tempfile::TempDir;

    fn create_sample_user_message(uuid: &str, session_id: &str, content: &str) -> String {
        format!(
            r#"{{"uuid":"{uuid}","sessionId":"{session_id}","timestamp":"2025-06-26T10:00:00Z","type":"user","message":{{"role":"user","content":"{content}"}}}}"#
        )
    }

    fn create_sample_assistant_message(uuid: &str, session_id: &str, content: &str) -> String {
        format!(
            r#"{{"uuid":"{uuid}","sessionId":"{session_id}","timestamp":"2025-06-26T10:01:00Z","type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"{content}"}}],"id":"msg_123","model":"claude-opus-4-20250514","usage":{{"input_tokens":100,"output_tokens":50}}}}}}"#
        )
    }

    /// A user/tool-result message whose `message.content` text is `visible`, while
    /// `result_stdout` lives only in the top-level `toolUseResult` field (mirrors
    /// how Read/Bash results are stored on disk).
    fn create_tool_result_message(
        uuid: &str,
        session_id: &str,
        visible: &str,
        result_stdout: &str,
    ) -> String {
        format!(
            r#"{{"uuid":"{uuid}","sessionId":"{session_id}","timestamp":"2025-06-26T10:02:00Z","type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"toolu_1","content":"{visible}"}}]}},"toolUseResult":{{"stdout":"{result_stdout}","stderr":"","interrupted":false}}}}"#
        )
    }

    #[tokio::test]
    async fn test_search_project_paths_survive_cache_and_custom_roots() {
        let first = TempDir::new().unwrap();
        let second = TempDir::new().unwrap();
        for (root, id) in [(first.path(), "first"), (second.path(), "second")] {
            let dir = root.join("projects/same-project");
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("session.jsonl"),
                create_sample_user_message(id, id, "shared needle"),
            )
            .unwrap();
        }
        // The emitted identity is the native spelling; the filter spells it
        // with `/` (mixed separators on Windows), which must still match.
        let emitted_path = first
            .path()
            .join("projects")
            .join("same-project")
            .to_string_lossy()
            .to_string();
        let selected_path = format!("{}/projects/same-project", first.path().to_string_lossy());
        for _ in 0..2 {
            for (root, expected) in [(first.path(), 1), (second.path(), 0)] {
                let results = search_messages(
                    root.to_string_lossy().to_string(),
                    "needle".into(),
                    serde_json::json!({"projectPaths": [selected_path]}),
                    Some(1),
                )
                .await
                .unwrap();
                assert_eq!(results.len(), expected);
                if let Some(hit) = results.first() {
                    let value = serde_json::to_value(hit).unwrap();
                    assert_eq!(value["projectPath"], emitted_path);
                    assert_eq!(value["projectName"], "same-project");
                }
            }
        }
        // The second root's same-named directory is another identity, so the
        // path-scoped search never walks it; the first is scanned once and
        // then served from cache.
        let scan_count = |root: &Path| {
            test_scan_count(
                &root
                    .join("projects")
                    .join("same-project")
                    .join("session.jsonl"),
            )
        };
        assert_eq!(scan_count(first.path()), 1);
        assert_eq!(scan_count(second.path()), 0);
        for root in [first.path(), second.path()] {
            let legacy = search_messages(
                root.to_string_lossy().to_string(),
                "needle".into(),
                serde_json::json!({"projects": ["same-project"]}),
                None,
            )
            .await
            .unwrap();
            assert_eq!(legacy.len(), 1);
            assert_eq!(scan_count(root), 1);
        }
    }

    #[tokio::test]
    async fn test_search_nested_session_keeps_project_path() {
        let temp = TempDir::new().unwrap();
        let project = temp.path().join("projects").join("app");
        let nested = project.join("session").join("subagents");
        fs::create_dir_all(&nested).unwrap();
        fs::write(
            nested.join("agent-a.jsonl"),
            create_sample_user_message("nested", "agent-a", "nested needle"),
        )
        .unwrap();
        let hits = search_messages(
            temp.path().to_string_lossy().to_string(),
            "needle".into(),
            // Spelled with `/`: mixed separators on Windows.
            serde_json::json!({"projectPaths": [format!("{}/projects/app", temp.path().to_string_lossy())]}),
            None,
        )
        .await
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].project_name.as_deref(), Some("app"));
        assert_eq!(hits[0].project_path.as_deref(), project.to_str());
    }

    #[test]
    fn test_project_path_key_folds_windows_spellings() {
        let key = |path: &str| project_path_key_for(path, true).into_owned();
        let expected = "c:/users/me/.claude/projects/-work-app";
        for spelling in [
            r"C:\Users\me\.claude\projects\-work-app",
            "C:/Users/me/.claude/projects/-work-app",
            r"C:\Users\me\.claude\projects/-work-app",
            r"c:\USERS\me/.claude\projects/-work-app",
            r"\\?\C:\Users\me\.claude\projects\-work-app",
        ] {
            assert_eq!(key(spelling), expected, "{spelling}");
        }
        for spelling in [
            r"\\wsl.localhost\Ubuntu\home\me\.claude\projects\-work-app",
            "//wsl.localhost/Ubuntu/home/me/.claude/projects/-work-app",
            r"\\wsl.localhost\Ubuntu/home\me/.claude/projects\-work-app",
            r"\\?\UNC\wsl.localhost\Ubuntu\home\me\.claude\projects\-work-app",
        ] {
            assert_eq!(
                key(spelling),
                "//wsl.localhost/ubuntu/home/me/.claude/projects/-work-app",
                "{spelling}"
            );
        }
        assert_eq!(key(r"codex:///C:\work\app"), key("codex:///c:/work/app"));
        assert_ne!(key(r"C:\work\app"), key(r"C:\work\app2"));
    }

    #[test]
    fn test_project_path_key_keeps_posix_paths_exact() {
        let key = |path| project_path_key_for(path, false);
        assert_eq!(key("/work/app"), "/work/app");
        // `\` is a filename character and case is significant off Windows.
        assert_ne!(key(r"/work\app"), key("/work/app"));
        assert_ne!(key("/Work/app"), key("/work/app"));
        assert!(matches!(key("/work/app"), Cow::Borrowed(_)));
    }

    #[test]
    fn test_path_filter_matches_the_platform_spellings_of_a_path() {
        let message = |path: &str| -> ClaudeMessage {
            serde_json::from_value(serde_json::json!({
                "uuid": "u", "sessionId": "s", "timestamp": "", "type": "user",
                "projectName": "app", "projectPath": path, "content": "needle"
            }))
            .unwrap()
        };
        let kept = |stored: &str, selected: &str| {
            apply_search_filters(
                vec![message(stored)],
                &serde_json::json!({ "projectPaths": [selected] }),
            )
            .len()
        };
        assert_eq!(kept("/work/app", "/work/app"), 1);
        assert_eq!(kept("/work/app", "/work/other"), 0);
        let on_windows = usize::from(cfg!(windows));
        assert_eq!(kept(r"C:\work\app", "C:/work/app"), on_windows);
        assert_eq!(kept(r"C:\work\app", r"c:\work/app"), on_windows);
        assert_eq!(kept(r"C:\work\app", r"C:\work\app"), 1);
    }

    #[test]
    fn test_path_filter_does_not_guess_missing_legacy_identity() {
        let legacy: ClaudeMessage = serde_json::from_value(serde_json::json!({
            "uuid": "old", "sessionId": "s", "timestamp": "", "type": "user",
            "projectName": "app", "content": "needle"
        }))
        .unwrap();
        assert!(legacy.project_path.is_none());
        assert!(apply_search_filters(
            vec![legacy.clone()],
            &serde_json::json!({
                "projectPaths": ["codex:///work/app"]
            })
        )
        .is_empty());
        assert_eq!(
            apply_search_filters(vec![legacy], &serde_json::json!({"projects": ["app"]})).len(),
            1
        );
    }

    #[tokio::test]
    async fn test_search_messages_basic() {
        let temp_dir = TempDir::new().unwrap();
        let projects_dir = temp_dir.path().join("projects");
        let project_dir = projects_dir.join("test-project");
        std::fs::create_dir_all(&project_dir).unwrap();

        let content = format!(
            "{}\n{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello Rust programming"),
            create_sample_assistant_message("uuid-2", "session-1", "Rust is great!")
        );

        // Create file directly in project dir
        let file_path = project_dir.join("test.jsonl");
        let mut file = File::create(&file_path).unwrap();
        file.write_all(content.as_bytes()).unwrap();

        let result = search_messages(
            temp_dir.path().to_string_lossy().to_string(),
            "Rust".to_string(),
            serde_json::json!({}),
            None,
        )
        .await;

        assert!(result.is_ok());
        let messages = result.unwrap();
        assert_eq!(messages.len(), 2); // Both messages contain "Rust"
    }

    #[tokio::test]
    async fn test_search_messages_matches_tool_use_result() {
        // Regression for #394: a query that appears ONLY in toolUseResult
        // (e.g. command output / file contents) must be found by global search,
        // mirroring the in-session FlexSearch index.
        let temp_dir = TempDir::new().unwrap();
        let project_dir = temp_dir.path().join("projects").join("test-project");
        std::fs::create_dir_all(&project_dir).unwrap();

        // The unique token only appears in toolUseResult.stdout, never in content.
        let content = format!(
            "{}\n",
            create_tool_result_message(
                "uuid-1",
                "session-1",
                "command output below",
                "ZmagicMarker99"
            )
        );
        let file_path = project_dir.join("test.jsonl");
        let mut file = File::create(&file_path).unwrap();
        file.write_all(content.as_bytes()).unwrap();

        let result = search_messages(
            temp_dir.path().to_string_lossy().to_string(),
            "ZmagicMarker99".to_string(),
            serde_json::json!({}),
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            result.len(),
            1,
            "global search must match text found only in toolUseResult (#394)"
        );
    }

    #[tokio::test]
    async fn test_search_messages_case_insensitive() {
        let temp_dir = TempDir::new().unwrap();
        let projects_dir = temp_dir.path().join("projects");
        let project_dir = projects_dir.join("test-project");
        std::fs::create_dir_all(&project_dir).unwrap();

        let content = format!(
            "{}\n",
            create_sample_user_message("uuid-1", "session-1", "HELLO World")
        );

        let file_path = project_dir.join("test.jsonl");
        let mut file = File::create(&file_path).unwrap();
        file.write_all(content.as_bytes()).unwrap();

        let result = search_messages(
            temp_dir.path().to_string_lossy().to_string(),
            "hello".to_string(), // lowercase
            serde_json::json!({}),
            None,
        )
        .await;

        assert!(result.is_ok());
        let messages = result.unwrap();
        assert_eq!(messages.len(), 1);
    }

    #[tokio::test]
    async fn test_search_messages_no_results() {
        let temp_dir = TempDir::new().unwrap();
        let projects_dir = temp_dir.path().join("projects");
        let project_dir = projects_dir.join("test-project");
        std::fs::create_dir_all(&project_dir).unwrap();

        let content = format!(
            "{}\n",
            create_sample_user_message("uuid-1", "session-1", "Hello World")
        );

        let file_path = project_dir.join("test.jsonl");
        let mut file = File::create(&file_path).unwrap();
        file.write_all(content.as_bytes()).unwrap();

        let result = search_messages(
            temp_dir.path().to_string_lossy().to_string(),
            "nonexistent".to_string(),
            serde_json::json!({}),
            None,
        )
        .await;

        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_search_messages_empty_projects_dir() {
        let temp_dir = TempDir::new().unwrap();
        // Don't create projects directory

        let result = search_messages(
            temp_dir.path().to_string_lossy().to_string(),
            "test".to_string(),
            serde_json::json!({}),
            None,
        )
        .await;

        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_search_messages_invalid_date_filter_returns_error() {
        let temp_dir = TempDir::new().unwrap();

        let result = search_messages(
            temp_dir.path().to_string_lossy().to_string(),
            "test".to_string(),
            serde_json::json!({
                "dateRange": ["invalid-date", "2026-02-20T00:00:00Z"]
            }),
            None,
        )
        .await;

        assert!(result.is_err());
        assert!(result
            .err()
            .unwrap_or_default()
            .contains("Invalid dateRange start"));
    }

    /// Two-file fixture: both files match `query_marker`, each with one
    /// message. Returns (`temp_dir`, `file_a`, `file_b`).
    fn two_file_fixture(query_marker: &str) -> (TempDir, PathBuf, PathBuf) {
        let temp_dir = TempDir::new().unwrap();
        let project_dir = temp_dir.path().join("projects").join("test-project");
        std::fs::create_dir_all(&project_dir).unwrap();

        let file_a = project_dir.join("session-a.jsonl");
        let mut writer = File::create(&file_a).unwrap();
        writeln!(
            writer,
            "{}",
            create_sample_user_message("uuid-a1", "session-a", &format!("{query_marker} in a"))
        )
        .unwrap();

        let file_b = project_dir.join("session-b.jsonl");
        let mut writer = File::create(&file_b).unwrap();
        writeln!(
            writer,
            "{}",
            create_sample_user_message("uuid-b1", "session-b", &format!("{query_marker} in b"))
        )
        .unwrap();

        (temp_dir, file_a, file_b)
    }

    async fn run_search(temp_dir: &TempDir, query: &str) -> Vec<ClaudeMessage> {
        search_messages(
            temp_dir.path().to_string_lossy().to_string(),
            query.to_string(),
            serde_json::json!({}),
            None,
        )
        .await
        .expect("search must succeed")
    }

    fn uuids(messages: &[ClaudeMessage]) -> Vec<&str> {
        let mut out: Vec<&str> = messages.iter().map(|m| m.uuid.as_str()).collect();
        out.sort_unstable();
        out
    }

    #[tokio::test]
    async fn error_filter_checks_only_the_matching_rows_on_demand_and_before_limiting() {
        let (temp, a, b) = two_file_fixture("flagProbe");
        fs::write(
            &b,
            create_sample_user_message("uuid-b1", "session-b", "flagProbe ERROR"),
        )
        .unwrap();
        let root = temp.path().to_string_lossy().into_owned();
        let checked = || {
            let mut cache = SEARCH_CACHE.lock().unwrap();
            let files = &cache.get(&cache_key(&root, "flagProbe")).unwrap().files;
            files
                .values()
                .flat_map(|file| &file.hits)
                .filter(|hit| hit.errors.get().is_some())
                .count()
        };
        let all = run_search(&temp, "flagProbe").await;
        assert_eq!(uuids(&all), ["uuid-a1", "uuid-b1"]);
        assert_eq!(checked(), 0);
        let before = (test_scan_count(&a), test_scan_count(&b));
        for (filter, expected) in [(true, "uuid-b1"), (false, "uuid-a1")] {
            let hits = search_messages(
                root.clone(),
                "flagProbe".into(),
                serde_json::json!({"hasErrors": filter}),
                Some(1),
            )
            .await
            .unwrap();
            assert_eq!(uuids(&hits), [expected]);
            assert_eq!(checked(), 2);
            assert_eq!((test_scan_count(&a), test_scan_count(&b)), before);
        }
        clear_search_cache_for_test();
        let hits = search_messages(
            root.clone(),
            "flagProbe".into(),
            serde_json::json!({"hasErrors": true}),
            Some(1),
        )
        .await
        .unwrap();
        assert_eq!(uuids(&hits), ["uuid-b1"]);
    }

    #[tokio::test]
    async fn cached_locations_reuse_large_matches_without_retaining_their_bodies() {
        let text = format!("pageMarker {}", "z".repeat(512 * 1024));
        let (temp, a, b) = two_file_fixture(&text);
        let root = temp.path().to_string_lossy().into_owned();
        let first = search_messages(
            root.clone(),
            "pageMarker".into(),
            serde_json::json!({}),
            Some(1),
        )
        .await
        .unwrap();
        assert_eq!(first.len(), 1);
        assert!(first[0]
            .content
            .as_ref()
            .unwrap()
            .as_str()
            .unwrap()
            .starts_with(&text));
        {
            let mut cache = SEARCH_CACHE.lock().unwrap();
            let entry = cache.get(&cache_key(&root, "pageMarker")).unwrap();
            assert_eq!(entry.files.values().map(|f| f.hits.len()).sum::<usize>(), 2);
            assert!(entry.bytes < 16 * 1024);
        }
        let before = (test_scan_count(&a), test_scan_count(&b));
        let all = run_search(&temp, "PAGEMARKER").await;
        assert_eq!(uuids(&all), ["uuid-a1", "uuid-b1"]);
        assert_eq!(first[0].uuid, all[0].uuid);
        assert_eq!((test_scan_count(&a), test_scan_count(&b)), before);
    }

    #[tokio::test]
    async fn search_rechecks_replaced_files_and_keeps_non_ascii_queries_distinct() {
        let (temp, a, b) = two_file_fixture("Äbc");
        assert_eq!(run_search(&temp, "Äbc").await.len(), 2);
        let old = fs::metadata(&a).unwrap();
        let replacement = temp.path().join("replacement");
        let mut writer = File::create(&replacement).unwrap();
        writeln!(
            writer,
            "{}",
            create_sample_user_message("uuid-a2", "session-a", "äbc in a")
        )
        .unwrap();
        assert_eq!(writer.metadata().unwrap().len(), old.len());
        writer.set_modified(old.modified().unwrap()).unwrap();
        drop(writer);
        fs::rename(replacement, &a).unwrap();
        assert_eq!(uuids(&run_search(&temp, "Äbc").await), ["uuid-b1"]);
        assert_eq!(test_scan_count(&b), 1);
        assert_eq!(uuids(&run_search(&temp, "äbc").await), ["uuid-a2"]);
    }

    #[tokio::test]
    /// Core invalidation behavior: an unchanged file is served from cache
    /// (no re-scan), an appended file is re-scanned, and the merged result
    /// after the append equals a cold scan.
    async fn test_search_cache_rescans_only_appended_file() {
        let (temp_dir, file_a, file_b) = two_file_fixture("cacheProbe42");

        let first = run_search(&temp_dir, "cacheProbe42").await;
        assert_eq!(uuids(&first), ["uuid-a1", "uuid-b1"]);
        assert_eq!(test_scan_count(&file_a), 1);
        assert_eq!(test_scan_count(&file_b), 1);

        // Unchanged corpus: served entirely from cache.
        let second = run_search(&temp_dir, "cacheProbe42").await;
        assert_eq!(uuids(&second), ["uuid-a1", "uuid-b1"]);
        assert_eq!(
            test_scan_count(&file_a),
            1,
            "unchanged file a must not re-scan"
        );
        assert_eq!(
            test_scan_count(&file_b),
            1,
            "unchanged file b must not re-scan"
        );

        // Append a matching message to file a only.
        let mut appender = std::fs::OpenOptions::new()
            .append(true)
            .open(&file_a)
            .unwrap();
        writeln!(
            appender,
            "{}",
            create_sample_user_message("uuid-a2", "session-a", "cacheProbe42 appended")
        )
        .unwrap();
        drop(appender);

        let third = run_search(&temp_dir, "cacheProbe42").await;
        assert_eq!(
            uuids(&third),
            ["uuid-a1", "uuid-a2", "uuid-b1"],
            "results must reflect a's new content and keep b's cached contribution"
        );
        assert_eq!(test_scan_count(&file_a), 2, "appended file a must re-scan");
        assert_eq!(
            test_scan_count(&file_b),
            1,
            "a change to file a must not evict file b's cached matches"
        );

        // Warm result must equal a cold scan of the same corpus.
        clear_search_cache_for_test();
        let cold = run_search(&temp_dir, "cacheProbe42").await;
        assert_eq!(
            serde_json::to_value(&third).unwrap(),
            serde_json::to_value(&cold).unwrap(),
            "warm search must equal a cold scan"
        );
    }

    #[tokio::test]
    /// A change to an unrelated file evicts nothing: only the changed file
    /// is re-scanned, even when it never matched the query.
    async fn test_search_unrelated_file_change_does_not_evict() {
        let (temp_dir, file_a, file_b) = two_file_fixture("evictProbe7");

        // Third file that does NOT match the query.
        let file_c = file_a.parent().unwrap().join("session-c.jsonl");
        let mut writer = File::create(&file_c).unwrap();
        writeln!(
            writer,
            "{}",
            create_sample_user_message("uuid-c1", "session-c", "nothing to see")
        )
        .unwrap();
        drop(writer);

        let first = run_search(&temp_dir, "evictProbe7").await;
        assert_eq!(uuids(&first), ["uuid-a1", "uuid-b1"]);
        assert_eq!(test_scan_count(&file_a), 1);
        assert_eq!(test_scan_count(&file_b), 1);
        assert_eq!(test_scan_count(&file_c), 1);

        // Append to the unrelated file only.
        let mut appender = std::fs::OpenOptions::new()
            .append(true)
            .open(&file_c)
            .unwrap();
        writeln!(
            appender,
            "{}",
            create_sample_user_message("uuid-c2", "session-c", "still unrelated")
        )
        .unwrap();
        drop(appender);

        let second = run_search(&temp_dir, "evictProbe7").await;
        assert_eq!(uuids(&second), ["uuid-a1", "uuid-b1"]);
        assert_eq!(
            test_scan_count(&file_a),
            1,
            "unrelated change must not re-scan file a"
        );
        assert_eq!(
            test_scan_count(&file_b),
            1,
            "unrelated change must not re-scan file b"
        );
        assert_eq!(test_scan_count(&file_c), 2, "changed file c must re-scan");
    }

    #[tokio::test]
    /// A temp+rename rewrite can keep the same (size, mtime) signature —
    /// explicit eviction must force a re-scan of that file only.
    async fn test_evict_file_forces_rescan_without_signature_change() {
        let (temp_dir, file_a, file_b) = two_file_fixture("evictExplicit3");

        let first = run_search(&temp_dir, "evictExplicit3").await;
        assert_eq!(uuids(&first), ["uuid-a1", "uuid-b1"]);
        assert_eq!(test_scan_count(&file_a), 1);
        assert_eq!(test_scan_count(&file_b), 1);

        // No file change at all — eviction alone must invalidate file a.
        evict_file_from_search_cache(&file_a);

        let second = run_search(&temp_dir, "evictExplicit3").await;
        assert_eq!(uuids(&second), ["uuid-a1", "uuid-b1"]);
        assert_eq!(test_scan_count(&file_a), 2, "evicted file must re-scan");
        assert_eq!(test_scan_count(&file_b), 1, "other files must stay cached");
    }

    #[tokio::test]
    /// Filters and limit are applied at serve time over cached raw matches:
    /// changing them must not trigger any re-scan.
    async fn test_search_filter_and_limit_changes_reuse_cached_matches() {
        let (temp_dir, file_a, file_b) = two_file_fixture("filterProbe9");

        let unfiltered = run_search(&temp_dir, "filterProbe9").await;
        assert_eq!(uuids(&unfiltered), ["uuid-a1", "uuid-b1"]);
        assert_eq!(test_scan_count(&file_a), 1);
        assert_eq!(test_scan_count(&file_b), 1);

        // Same query with a filter and a limit: served from cached matches.
        let limited = search_messages(
            temp_dir.path().to_string_lossy().to_string(),
            "filterProbe9".to_string(),
            serde_json::json!({ "messageType": "user" }),
            Some(1),
        )
        .await
        .expect("filtered search must succeed");
        assert_eq!(limited.len(), 1);
        assert_eq!(
            test_scan_count(&file_a),
            1,
            "filter/limit change must not re-scan file a"
        );
        assert_eq!(
            test_scan_count(&file_b),
            1,
            "filter/limit change must not re-scan file b"
        );

        // Cold-scan equivalence for the filtered call.
        clear_search_cache_for_test();
        let cold = search_messages(
            temp_dir.path().to_string_lossy().to_string(),
            "filterProbe9".to_string(),
            serde_json::json!({ "messageType": "user" }),
            Some(1),
        )
        .await
        .expect("cold filtered search must succeed");
        assert_eq!(
            serde_json::to_value(&limited).unwrap(),
            serde_json::to_value(&cold).unwrap()
        );
    }

    #[tokio::test]
    /// Deleted files drop out of the merged result and new files are picked
    /// up, while untouched files stay cached.
    async fn test_search_detects_deleted_and_new_files() {
        let (temp_dir, file_a, file_b) = two_file_fixture("lifecycleProbe3");

        let first = run_search(&temp_dir, "lifecycleProbe3").await;
        assert_eq!(uuids(&first), ["uuid-a1", "uuid-b1"]);

        std::fs::remove_file(&file_b).unwrap();
        let file_c = file_a.parent().unwrap().join("session-c.jsonl");
        let mut writer = File::create(&file_c).unwrap();
        writeln!(
            writer,
            "{}",
            create_sample_user_message("uuid-c1", "session-c", "lifecycleProbe3 in c")
        )
        .unwrap();
        drop(writer);

        let second = run_search(&temp_dir, "lifecycleProbe3").await;
        assert_eq!(
            uuids(&second),
            ["uuid-a1", "uuid-c1"],
            "deleted file b must drop out; new file c must be picked up"
        );
        assert_eq!(test_scan_count(&file_a), 1, "untouched file a stays cached");
        assert_eq!(test_scan_count(&file_c), 1);
    }

    /// A session file linked into the history root from elsewhere is never
    /// searched; only the files that are there are (#696 review).
    #[cfg(unix)]
    #[tokio::test]
    async fn test_search_never_reads_a_session_file_through_a_symlink() {
        let temp_dir = TempDir::new().unwrap();
        let project_dir = temp_dir.path().join("projects").join("p");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(
            project_dir.join("inside.jsonl"),
            create_sample_user_message("uuid-in", "inside", "needle inside") + "\n",
        )
        .unwrap();
        let outside = TempDir::new().unwrap();
        let outside_file = outside.path().join("private.jsonl");
        std::fs::write(
            &outside_file,
            create_sample_user_message("uuid-out", "private", "needle outside") + "\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside_file, project_dir.join("escaped.jsonl")).unwrap();

        let messages = search_messages(
            temp_dir.path().to_string_lossy().to_string(),
            "needle".to_string(),
            serde_json::json!({}),
            None,
        )
        .await
        .unwrap();
        let sessions: Vec<&str> = messages.iter().map(|m| m.session_id.as_str()).collect();
        assert_eq!(sessions, ["inside"]);
    }

    /// The root itself may be reached through a symlink (a symlinked
    /// `~/.claude` or `projects/`, #355): its files are still searched.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_search_reads_a_root_reached_through_a_symlink() {
        let real = TempDir::new().unwrap();
        let real_projects = real.path().join("real-projects");
        let project_dir = real_projects.join("p");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(
            project_dir.join("inside.jsonl"),
            create_sample_user_message("uuid-in", "inside", "needle inside") + "\n",
        )
        .unwrap();
        let base = TempDir::new().unwrap();
        std::os::unix::fs::symlink(&real_projects, base.path().join("projects")).unwrap();
        let linked_base = TempDir::new().unwrap();
        let linked = linked_base.path().join("claude");
        std::os::unix::fs::symlink(base.path(), &linked).unwrap();

        for claude_path in [base.path().to_path_buf(), linked] {
            let messages = search_messages(
                claude_path.to_string_lossy().to_string(),
                "needle".to_string(),
                serde_json::json!({}),
                None,
            )
            .await
            .unwrap();
            assert_eq!(messages.len(), 1, "{}", claude_path.display());
        }
    }

    // ---- Raw-line prefilter equivalence ----

    /// Scan `lines` (one JSONL file) with and without the raw-line
    /// prefilter; the prefilter is only enabled when sound for `query`,
    /// exactly as `search_messages_blocking` does.
    fn scan_with_and_without_prefilter(
        lines: &[String],
        query: &str,
    ) -> (Vec<ClaudeMessage>, Vec<ClaudeMessage>) {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("session.jsonl");
        std::fs::write(&file_path, lines.join("\n")).unwrap();
        let root = std::fs::canonicalize(temp_dir.path()).unwrap();
        let matcher = build_matcher(query);
        let scan = |prefilter| {
            let file = search_in_file(&file_path, &root, &matcher, prefilter, false).unwrap();
            let selected: Vec<_> = file.hits.iter().enumerate().collect();
            let mut output = vec![None; selected.len()];
            visit_selected(
                &file_path,
                &root,
                temp_dir.path(),
                &matcher,
                file.version,
                selected,
                |slot, message| output[slot] = Some(message),
            )
            .unwrap();
            output.into_iter().flatten().collect()
        };
        (scan(raw_prefilter_is_sound(query)), scan(false))
    }

    /// A user line whose `message.content` is the already-JSON-encoded
    /// string body `encoded` (written verbatim between the quotes).
    fn raw_user_line(uuid: &str, encoded: &str) -> String {
        format!(
            r#"{{"uuid":"{uuid}","sessionId":"s","timestamp":"2025-06-26T10:00:00Z","type":"user","message":{{"role":"user","content":"{encoded}"}}}}"#
        )
    }

    fn assert_prefilter_equivalent(lines: &[String], query: &str, expected_uuids: &[&str]) {
        let (prefiltered, unfiltered) = scan_with_and_without_prefilter(lines, query);
        assert_eq!(
            serde_json::to_value(&prefiltered).unwrap(),
            serde_json::to_value(&unfiltered).unwrap(),
            "prefiltered scan must equal the unfiltered scan for {query:?}"
        );
        assert_eq!(uuids(&prefiltered), expected_uuids, "query {query:?}");
    }

    #[test]
    fn test_raw_prefilter_disabled_for_characters_json_may_escape() {
        assert!(raw_prefilter_is_sound("plain text 테스트 🦀"));
        for query in [
            "say \"hi\"",
            r"C:\Users",
            "a/b",
            "line1\nline2",
            "tab\there",
        ] {
            assert!(!raw_prefilter_is_sound(query), "{query:?}");
        }
    }

    #[test]
    fn test_raw_prefilter_matches_escaped_quotes_backslashes_slashes_and_newlines() {
        let lines = vec![
            raw_user_line("quote", r#"she said \"hi\" twice"#),
            raw_user_line("backslash", r"path C:\\Users\\dev"),
            raw_user_line("slash-escaped", r"open a\/b now"),
            raw_user_line("slash-literal", "open a/b now"),
            raw_user_line("newline", r"line1\nline2"),
            raw_user_line("unrelated", "nothing here"),
        ];
        assert_prefilter_equivalent(&lines, "said \"hi\"", &["quote"]);
        assert_prefilter_equivalent(&lines, r"C:\Users", &["backslash"]);
        assert_prefilter_equivalent(&lines, "a/b", &["slash-escaped", "slash-literal"]);
        assert_prefilter_equivalent(&lines, "line1\nline2", &["newline"]);
    }

    #[test]
    fn test_raw_prefilter_matches_non_ascii_stored_literally_and_escaped() {
        let lines = vec![
            raw_user_line("korean-literal", "테스트 통과"),
            raw_user_line("korean-escaped", r"\uD14C\uC2A4\uD2B8 \uD1B5\uACFC"),
            raw_user_line("emoji-literal", "rust 🦀 crab"),
            raw_user_line("emoji-escaped", r"rust \ud83e\udd80 crab"),
            raw_user_line("ascii-escaped", r"\u0041BC def"),
            raw_user_line("unrelated", "nothing here"),
        ];
        assert_prefilter_equivalent(&lines, "테스트", &["korean-escaped", "korean-literal"]);
        assert_prefilter_equivalent(&lines, "🦀", &["emoji-escaped", "emoji-literal"]);
        assert_prefilter_equivalent(&lines, "abc", &["ascii-escaped"]);
    }

    #[test]
    fn test_raw_prefilter_is_case_insensitive_and_skips_control_escapes() {
        let lines = vec![
            raw_user_line("upper", "HELLO World"),
            raw_user_line("ansi", r"\u001b[32mok\u001B[0m 128 tests passed"),
            raw_user_line("ansi-other", r"\u001b[33mwarning\u001b[0m"),
        ];
        assert_prefilter_equivalent(&lines, "hello world", &["upper"]);
        assert_prefilter_equivalent(&lines, "Tests Passed", &["ansi"]);

        // Control-only `\u` escapes cannot form a prefilter-eligible query,
        // so such lines are still skipped without parsing.
        assert!(unicode_escapes_only_produce_controls(
            br"a \u001b[0m \u001F b"
        ));
        assert!(!unicode_escapes_only_produce_controls(br"\u0041"));
        assert!(!unicode_escapes_only_produce_controls(br"\ud83e\udd80"));
        assert!(!unicode_escapes_only_produce_controls(br"truncated \u00"));
    }

    #[test]
    fn test_raw_prefilter_searches_tool_payloads_like_unfiltered_scan() {
        let lines = vec![
            create_tool_result_message("tool", "s", "visible", r"Zmarker\u0031 out"),
            create_sample_assistant_message("assistant", "s", "has zmarker1 too"),
            r#"{"uuid":"summary","type":"summary","summary":"zmarker1 in summary"}"#.to_string(),
            r#"{"uuid":"key-only","type":"user","message":{"role":"user","content":"x"},"toolUse":{"zmarker1":1}}"#.to_string(),
        ];
        assert_prefilter_equivalent(&lines, "zmarker1", &["assistant", "tool"]);
    }

    /// Characters chosen to exercise every escape class: plain ASCII (both
    /// cases), escapable punctuation, control characters, multi-byte BMP
    /// and astral (surrogate pair) characters.
    const PROP_ALPHABET: &[char] = &[
        'a', 'b', 'A', 'B', ' ', '"', '\\', '/', '\n', '\t', '\u{1b}', '가', 'é', '🦀',
    ];

    /// JSON-encode `chars` choosing, per character, between a literal byte
    /// sequence (when legal), a short escape and a `\uXXXX` escape.
    fn encode_json_string(chars: &[(usize, u8)]) -> String {
        let mut out = String::new();
        for &(index, style) in chars {
            let c = PROP_ALPHABET[index % PROP_ALPHABET.len()];
            let short = match c {
                '"' => Some("\\\""),
                '\\' => Some("\\\\"),
                '/' => Some("\\/"),
                '\n' => Some("\\n"),
                '\t' => Some("\\t"),
                _ => None,
            };
            let literal_ok = c != '"' && c != '\\' && c >= ' ';
            match (style % 3, short) {
                (0, _) if literal_ok => out.push(c),
                (0 | 1, Some(short)) => out.push_str(short),
                _ => {
                    let mut units = [0u16; 2];
                    for unit in c.encode_utf16(&mut units) {
                        if style % 2 == 0 {
                            out.push_str(&format!("\\u{unit:04x}"));
                        } else {
                            out.push_str(&format!("\\u{unit:04X}"));
                        }
                    }
                }
            }
        }
        out
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(256))]

        #[test]
        fn prop_raw_prefilter_never_changes_scan_results(
            entries in proptest::collection::vec(
                (
                    0usize..3,
                    proptest::collection::vec((0usize..64, 0u8..6), 0..12),
                    proptest::collection::vec((0usize..64, 0u8..6), 0..12),
                ),
                1..8,
            ),
            query in proptest::collection::vec(0usize..64, 1..4),
        ) {
            let lines: Vec<String> = entries
                .iter()
                .enumerate()
                .map(|(i, (kind, content, stdout))| {
                    let message_type = ["user", "assistant", "summary"][*kind];
                    format!(
                        r#"{{"uuid":"u{i}","sessionId":"s","timestamp":"2025-06-26T10:00:00Z","type":"{message_type}","message":{{"role":"{message_type}","content":[{{"type":"text","text":"{}"}}]}},"toolUseResult":{{"stdout":"{}"}}}}"#,
                        encode_json_string(content),
                        encode_json_string(stdout),
                    )
                })
                .collect();
            let query: String = query
                .iter()
                .map(|index| PROP_ALPHABET[index % PROP_ALPHABET.len()])
                .collect();

            let (prefiltered, unfiltered) = scan_with_and_without_prefilter(&lines, &query);
            proptest::prop_assert_eq!(
                serde_json::to_value(&prefiltered).unwrap(),
                serde_json::to_value(&unfiltered).unwrap()
            );
        }
    }

    // ---- Project-scoped walk ----

    fn write_session(dir: &Path, file_name: &str, lines: &[String]) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(file_name);
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        path
    }

    fn user_line_at(uuid: &str, session_id: &str, minute: u32, content: &str) -> String {
        format!(
            r#"{{"uuid":"{uuid}","sessionId":"{session_id}","timestamp":"2025-06-26T10:{minute:02}:00Z","type":"user","message":{{"role":"user","content":"{content}"}}}}"#
        )
    }

    /// Three projects (alpha, beta, gamma), alpha with a nested subagent
    /// file, every message matching `marker` at a distinct timestamp.
    /// Returns the temp dir and every session file by name.
    fn three_project_fixture(marker: &str) -> (TempDir, HashMap<&'static str, PathBuf>) {
        let temp_dir = TempDir::new().unwrap();
        let projects = temp_dir.path().join("projects");
        let line = |uuid: &str, session: &str, minute: u32| {
            user_line_at(uuid, session, minute, &format!("{marker} {uuid}"))
        };
        let mut files = HashMap::new();
        files.insert(
            "alpha-1",
            write_session(
                &projects.join("alpha"),
                "a1.jsonl",
                &[line("a1-1", "a1", 1), line("a1-2", "a1", 2)],
            ),
        );
        files.insert(
            "alpha-2",
            write_session(
                &projects.join("alpha"),
                "a2.jsonl",
                &[line("a2-1", "a2", 3)],
            ),
        );
        files.insert(
            "alpha-subagent",
            write_session(
                &projects.join("alpha").join("a1").join("subagents"),
                "agent-x.jsonl",
                &[line("sub-1", "a1", 4)],
            ),
        );
        files.insert(
            "beta-1",
            write_session(
                &projects.join("beta"),
                "b1.jsonl",
                &[line("b1-1", "b1", 5), line("b1-2", "b1", 6)],
            ),
        );
        files.insert(
            "gamma-1",
            write_session(
                &projects.join("gamma"),
                "g1.jsonl",
                &[line("g1-1", "g1", 7)],
            ),
        );
        (temp_dir, files)
    }

    async fn run_filtered(
        temp_dir: &TempDir,
        query: &str,
        filters: serde_json::Value,
        limit: Option<usize>,
    ) -> Vec<ClaudeMessage> {
        search_messages(
            temp_dir.path().to_string_lossy().to_string(),
            query.to_string(),
            filters,
            limit,
        )
        .await
        .expect("search must succeed")
    }

    /// Reference for a `projects` filter: the unscoped (full-walk) result,
    /// filtered and limited afterwards — the pre-scoping behavior.
    async fn unscoped_reference(
        temp_dir: &TempDir,
        query: &str,
        projects: &[&str],
        limit: usize,
    ) -> serde_json::Value {
        let all = run_filtered(temp_dir, query, serde_json::json!({}), Some(usize::MAX)).await;
        let mut kept: Vec<ClaudeMessage> = all
            .into_iter()
            .filter(|m| {
                m.project_name
                    .as_deref()
                    .is_some_and(|name| projects.contains(&name))
            })
            .collect();
        kept.truncate(limit);
        serde_json::to_value(kept).unwrap()
    }

    #[tokio::test]
    async fn test_scoped_walk_matches_unscoped_filtering() {
        let (temp_dir, _files) = three_project_fixture("scopeProbe1");

        for (projects, limit) in [
            (vec!["alpha"], 100),
            (vec!["alpha", "gamma"], 100),
            (vec!["beta", "alpha"], 2),
        ] {
            let scoped = run_filtered(
                &temp_dir,
                "scopeProbe1",
                serde_json::json!({ "projects": projects }),
                Some(limit),
            )
            .await;
            let reference = unscoped_reference(&temp_dir, "scopeProbe1", &projects, limit).await;
            assert_eq!(
                serde_json::to_value(&scoped).unwrap(),
                reference,
                "scoped walk must equal unscoped filtering for {projects:?} (limit {limit})"
            );
        }

        // Subagent files are walked under their project and belong to it,
        // so the project filter keeps them.
        let alpha = run_filtered(
            &temp_dir,
            "scopeProbe1",
            serde_json::json!({ "projects": ["alpha"] }),
            None,
        )
        .await;
        assert_eq!(uuids(&alpha), ["a1-1", "a1-2", "a2-1", "sub-1"]);
    }

    #[tokio::test]
    async fn test_project_paths_scope_the_walk_exactly() {
        let (temp_dir, files) = three_project_fixture("scopePaths5");
        let projects = temp_dir.path().join("projects");
        let path_of = |name: &str| projects.join(name).to_string_lossy().to_string();

        let alpha = run_filtered(
            &temp_dir,
            "scopePaths5",
            serde_json::json!({ "projectPaths": [path_of("alpha")] }),
            None,
        )
        .await;
        assert_eq!(uuids(&alpha), ["a1-1", "a1-2", "a2-1", "sub-1"]);
        assert!(alpha
            .iter()
            .all(|m| m.project_path.as_deref() == Some(path_of("alpha").as_str())));
        for name in ["beta-1", "gamma-1"] {
            assert_eq!(test_scan_count(&files[name]), 0, "{name} is never walked");
        }

        // Both filters must hold: a name and a path of different projects
        // select nothing; a path outside this root walks nothing.
        let mismatched = run_filtered(
            &temp_dir,
            "scopePaths5",
            serde_json::json!({ "projects": ["beta"], "projectPaths": [path_of("alpha")] }),
            None,
        )
        .await;
        assert!(mismatched.is_empty());
        let foreign = run_filtered(
            &temp_dir,
            "scopePaths5",
            serde_json::json!({ "projectPaths": ["codex:///work/alpha"] }),
            None,
        )
        .await;
        assert!(foreign.is_empty());
        for name in ["beta-1", "gamma-1"] {
            assert_eq!(test_scan_count(&files[name]), 0, "{name} is never walked");
        }
    }

    #[tokio::test]
    async fn test_scoped_walk_ignores_invalid_duplicate_and_missing_names() {
        let (temp_dir, _files) = three_project_fixture("scopeProbe2");

        let messy = run_filtered(
            &temp_dir,
            "scopeProbe2",
            serde_json::json!({ "projects": ["alpha", "alpha", "", ".", "..", "../beta", "beta/x", "missing"] }),
            None,
        )
        .await;
        assert_eq!(uuids(&messy), ["a1-1", "a1-2", "a2-1", "sub-1"]);

        let only_invalid = run_filtered(
            &temp_dir,
            "scopeProbe2",
            serde_json::json!({ "projects": ["../beta", "missing"] }),
            None,
        )
        .await;
        assert!(
            only_invalid.is_empty(),
            "invalid names must never escape projects/"
        );

        // An empty selection is no restriction at all.
        let empty = run_filtered(
            &temp_dir,
            "scopeProbe2",
            serde_json::json!({ "projects": [] }),
            None,
        )
        .await;
        assert_eq!(empty.len(), 7);
    }

    #[tokio::test]
    async fn test_scoped_search_keeps_other_projects_cached() {
        let (temp_dir, files) = three_project_fixture("scopeCache3");
        let scoped = |name: &str| serde_json::json!({ "projects": [name] });

        // Scoped searches populate the per-query entry project by project.
        run_filtered(&temp_dir, "scopeCache3", scoped("alpha"), None).await;
        run_filtered(&temp_dir, "scopeCache3", scoped("beta"), None).await;
        assert_eq!(test_scan_count(&files["alpha-1"]), 1);
        assert_eq!(test_scan_count(&files["beta-1"]), 1);
        assert_eq!(
            test_scan_count(&files["gamma-1"]),
            0,
            "gamma is never walked"
        );

        // A scoped search must not evict the other project's cached matches.
        run_filtered(&temp_dir, "scopeCache3", scoped("alpha"), None).await;
        assert_eq!(test_scan_count(&files["alpha-1"]), 1, "alpha stays cached");

        // The unscoped search reuses both projects and scans only gamma.
        let all = run_search(&temp_dir, "scopeCache3").await;
        assert_eq!(all.len(), 7);
        for name in ["alpha-1", "alpha-2", "alpha-subagent", "beta-1", "gamma-1"] {
            assert_eq!(test_scan_count(&files[name]), 1, "{name} scanned once");
        }

        // A scoped search after an unscoped one is served from cache too.
        run_filtered(&temp_dir, "scopeCache3", scoped("beta"), None).await;
        assert_eq!(test_scan_count(&files["beta-1"]), 1);
    }

    #[tokio::test]
    async fn test_scoped_search_prunes_deleted_files_in_scope_only() {
        let (temp_dir, files) = three_project_fixture("scopePrune4");
        run_search(&temp_dir, "scopePrune4").await;

        std::fs::remove_file(&files["alpha-2"]).unwrap();
        let alpha = run_filtered(
            &temp_dir,
            "scopePrune4",
            serde_json::json!({ "projects": ["alpha"] }),
            None,
        )
        .await;
        assert_eq!(
            uuids(&alpha),
            ["a1-1", "a1-2", "sub-1"],
            "deleted file drops out"
        );

        let all = run_search(&temp_dir, "scopePrune4").await;
        assert_eq!(
            uuids(&all),
            ["a1-1", "a1-2", "b1-1", "b1-2", "g1-1", "sub-1"]
        );
        assert_eq!(test_scan_count(&files["beta-1"]), 1, "beta stays cached");

        // Warm result equals a cold scan.
        clear_search_cache_for_test();
        let cold = run_search(&temp_dir, "scopePrune4").await;
        assert_eq!(
            serde_json::to_value(&all).unwrap(),
            serde_json::to_value(&cold).unwrap()
        );
    }

    // ---- sessionIds filter ----

    #[tokio::test]
    async fn test_session_ids_filter_applies_before_limit() {
        let (temp_dir, _files) = three_project_fixture("sessionProbe5");

        // Newer sessions exist, yet with limit 1 the newest a1 match must
        // still be returned: the filter runs before the limit.
        let a1 = run_filtered(
            &temp_dir,
            "sessionProbe5",
            serde_json::json!({ "sessionIds": ["a1"] }),
            Some(1),
        )
        .await;
        assert_eq!(
            uuids(&a1),
            ["sub-1"],
            "subagent lines carry the parent sessionId"
        );

        let several = run_filtered(
            &temp_dir,
            "sessionProbe5",
            serde_json::json!({ "sessionIds": ["a2", "g1", "unknown"] }),
            None,
        )
        .await;
        assert_eq!(uuids(&several), ["a2-1", "g1-1"]);

        let combined = run_filtered(
            &temp_dir,
            "sessionProbe5",
            serde_json::json!({ "sessionIds": ["a1", "b1"], "projects": ["alpha"] }),
            None,
        )
        .await;
        assert_eq!(uuids(&combined), ["a1-1", "a1-2", "sub-1"]);

        let empty = run_filtered(
            &temp_dir,
            "sessionProbe5",
            serde_json::json!({ "sessionIds": [] }),
            None,
        )
        .await;
        assert_eq!(empty.len(), 7, "an empty selection is no restriction");
    }

    #[test]
    fn test_validate_session_ids_filter() {
        assert!(validate_search_filters(&serde_json::json!({ "sessionIds": ["a", "b"] })).is_ok());
        assert!(validate_search_filters(&serde_json::json!({ "sessionIds": [] })).is_ok());
        assert!(validate_search_filters(&serde_json::json!({ "sessionIds": null })).is_ok());
        for invalid in [
            serde_json::json!({ "sessionIds": "a" }),
            serde_json::json!({ "sessionIds": ["a", 1] }),
            serde_json::json!({ "sessionIds": {} }),
        ] {
            let error = validate_search_filters(&invalid).unwrap_err();
            assert!(error.contains("Invalid sessionIds filter"), "{error}");
        }
    }
}
