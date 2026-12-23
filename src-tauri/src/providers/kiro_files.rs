//! The Kiro file stores under the Kiro home directory (`<kiro_home>/sessions`):
//! the CLI store (`cli/<id>.json` + `cli/<id>.jsonl`) and the `sess_` store
//! (`<workspace-hash>/sess_<uuid>/session.json` + `messages.jsonl`).
//!
//! Layouts, evidence pins and the fields this reader leaves out are described
//! in `providers::kiro`'s module docs; this module owns reading and converting
//! them. Everything is read-only and symlink-safe: a store root may be reached
//! through a link (a symlinked `~/.kiro`), but nothing inside it is followed,
//! every file goes through `open_session_file`, and sizes are capped.
//!
//! Session addressing (the part after `kiro://`; SQLite conversation ids are
//! bare UUIDs, so these can never collide with them):
//! - `cli/<id>` — `<id>` is the `.jsonl` file stem;
//! - `sess/<workspace-hash>/<sess_dir>` — the folder names on disk.
//!
//! The path never carries a filesystem path: a locator is validated segment by
//! segment and resolved under the store root.

use crate::commands::stats::session_files::open_session_file;
use crate::models::ClaudeMessage;
use crate::utils::build_provider_message;
use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};

const PROVIDER: &str = "kiro";
const SESSIONS_DIR: &str = "sessions";
const CLI_DIR: &str = "cli";
const SESS_PREFIX: &str = "sess_";
const SESS_META_FILE: &str = "session.json";
const SESS_MESSAGES_FILE: &str = "messages.jsonl";
/// Locator prefixes (after `kiro://`).
pub(super) const CLI_LOCATOR: &str = "cli/";
pub(super) const SESS_LOCATOR: &str = "sess/";
/// A header (`<id>.json`, `session.json`) holds metadata and, for the CLI,
/// per-turn usage records; far larger than a few MiB is not one.
const HEADER_MAX_BYTES: u64 = 64 << 20;
/// A transcript is read as a stream, but still bounded.
const MESSAGES_MAX_BYTES: u64 = 512 << 20;
/// A path segment of a locator (a file stem or folder name).
const SEGMENT_MAX_CHARS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Store {
    /// `sessions/cli/<id>.json` + `<id>.jsonl`.
    Cli,
    /// `sessions/<workspace-hash>/sess_<uuid>/`.
    Sess,
}

/// One session found in a file store, with its header read.
#[derive(Debug, Clone)]
pub(super) struct StoredSession {
    /// `cli/<id>` or `sess/<hash>/<sess_dir>`; `kiro://<locator>` addresses it.
    pub locator: String,
    /// The session's own id (header `session_id` / `id`, else the file stem or
    /// folder name).
    pub actual_id: String,
    /// Working directory (CLI `cwd`, `sess_` `workspacePaths[0]`), trimmed.
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub created: Option<DateTime<Utc>>,
    pub updated: Option<DateTime<Utc>>,
    /// Model id from the header, shown on assistant messages.
    pub model: Option<String>,
    /// Transcript modification time, the fallback for a header without times.
    pub modified: Option<DateTime<Utc>>,
}

// ============================================================================
// Kiro home
// ============================================================================

/// The Kiro home directory: `$KIRO_HOME`, else `~/.kiro`.
pub(super) fn kiro_home() -> Option<PathBuf> {
    resolve_kiro_home(
        std::env::var_os("KIRO_HOME").as_deref(),
        dirs::home_dir().as_deref(),
    )
}

/// `KIRO_HOME` per the Kiro docs: it only counts when it is an absolute path
/// that is not a filesystem root, the home directory or one of its ancestors;
/// anything else (unset, empty, relative, root, home, ancestor of home) falls
/// back to `<home>/.kiro`. Judged on the path with its `.` and `..` resolved
/// lexically (`~/work/..` is the home directory), not on the disk; the
/// resolved path is the one used.
pub(super) fn resolve_kiro_home(env: Option<&OsStr>, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(value) = env.filter(|value| !value.is_empty()) {
        let path = Path::new(value);
        if path.is_absolute() {
            let resolved = lexically_resolved(path);
            let usable = resolved.parent().is_some()
                && home.is_none_or(|home| !lexically_resolved(home).starts_with(&resolved));
            if usable {
                return Some(resolved);
            }
        }
    }
    Some(home?.join(".kiro"))
}

/// `path` with `.` dropped and each `..` removing the component before it
/// (a `..` at the root stays at the root).
fn lexically_resolved(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other),
        }
    }
    resolved
}

/// `<kiro_home>/sessions`, canonical, when it is a directory (the root itself
/// may be a symlink; nothing under it is followed).
fn sessions_root(kiro_home: &Path) -> Option<PathBuf> {
    let root = fs::canonicalize(kiro_home.join(SESSIONS_DIR)).ok()?;
    root.is_dir().then_some(root)
}

/// The sessions directory, whether or not it exists; used as a store root for
/// provider detection and file watching.
pub(super) fn sessions_dir(kiro_home: &Path) -> PathBuf {
    kiro_home.join(SESSIONS_DIR)
}

// ============================================================================
// Discovery
// ============================================================================

/// Locator segments are file or folder names that end up in a URI: a plain
/// name only.
fn is_valid_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.chars().count() <= SEGMENT_MAX_CHARS
        && !segment.starts_with('.')
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir())
}

fn is_real_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

/// Names of the real (non-symlink) subdirectories or files of `dir`. A
/// directory that is not there is empty; one that cannot be read, and an entry
/// that cannot be listed, are logged and the rest is still read.
fn entry_names(dir: &Path, want_dir: bool) -> Vec<String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                log::warn!("Kiro: {} cannot be listed: {error}", dir.display());
            }
            return Vec::new();
        }
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                log::warn!(
                    "Kiro: an entry of {} cannot be read: {error}",
                    dir.display()
                );
                continue;
            }
        };
        match entry.file_type() {
            Ok(kind) if (want_dir && kind.is_dir()) || (!want_dir && kind.is_file()) => {
                match entry.file_name().into_string() {
                    Ok(name) => names.push(name),
                    Err(name) => {
                        log::warn!(
                            "Kiro: {} in {} is not UTF-8; skipped",
                            name.display(),
                            dir.display()
                        );
                    }
                }
            }
            Ok(_) => {}
            Err(error) => log::warn!(
                "Kiro: {} in {} cannot be inspected: {error}",
                entry.file_name().to_string_lossy(),
                dir.display()
            ),
        }
    }
    names.sort();
    names
}

/// A session's files, before any header is read.
#[derive(Clone)]
struct Candidate {
    store: Store,
    locator: String,
    stem: String,
    meta: PathBuf,
    messages: PathBuf,
}

fn cli_candidates(root: &Path) -> Vec<Candidate> {
    let dir = root.join(CLI_DIR);
    if !is_real_dir(&dir) {
        return Vec::new();
    }
    entry_names(&dir, false)
        .into_iter()
        .filter_map(|name| {
            let stem = name.strip_suffix(".jsonl")?;
            is_valid_segment(stem).then(|| Candidate {
                store: Store::Cli,
                locator: format!("{CLI_LOCATOR}{stem}"),
                stem: stem.to_string(),
                meta: dir.join(format!("{stem}.json")),
                messages: dir.join(format!("{stem}.jsonl")),
            })
        })
        .collect()
}

fn sess_candidates(root: &Path) -> Vec<Candidate> {
    let mut found = Vec::new();
    for hash in entry_names(root, true) {
        if hash == CLI_DIR || !is_valid_segment(&hash) {
            continue;
        }
        let workspace = root.join(&hash);
        for dir_name in entry_names(&workspace, true) {
            if !dir_name.starts_with(SESS_PREFIX) || !is_valid_segment(&dir_name) {
                continue;
            }
            let dir = workspace.join(&dir_name);
            let messages = dir.join(SESS_MESSAGES_FILE);
            if is_real_file(&messages) {
                found.push(Candidate {
                    store: Store::Sess,
                    locator: format!("{SESS_LOCATOR}{hash}/{dir_name}"),
                    stem: dir_name,
                    meta: dir.join(SESS_META_FILE),
                    messages,
                });
            }
        }
    }
    found
}

/// Whether any file-store session exists (no header is read).
pub(super) fn has_sessions(kiro_home: &Path) -> bool {
    sessions_root(kiro_home)
        .is_some_and(|root| !cli_candidates(&root).is_empty() || !sess_candidates(&root).is_empty())
}

/// Every file-store session with its header read, newest first.
pub(super) fn list_sessions(kiro_home: &Path) -> Vec<StoredSession> {
    let Some(root) = sessions_root(kiro_home) else {
        return Vec::new();
    };
    let mut sessions: Vec<StoredSession> = cli_candidates(&root)
        .into_iter()
        .chain(sess_candidates(&root))
        .map(|candidate| read_header(&root, candidate))
        .collect();
    sessions.sort_by_key(|s| std::cmp::Reverse(s.last_time()));
    sessions
}

impl StoredSession {
    /// When the session last changed: the header's `updated`, else its
    /// `created`, else the transcript's modification time.
    pub fn last_time(&self) -> Option<DateTime<Utc>> {
        self.updated.or(self.created).or(self.modified)
    }
}

// ============================================================================
// Headers
// ============================================================================

/// A header file read whole, capped; `None` for a missing or unreadable one.
fn read_header_file(path: &Path, root: &Path) -> Option<Value> {
    if !is_real_file(path) {
        return None;
    }
    let text = open_session_file(path, root).and_then(|(file, meta)| {
        if meta.len() > HEADER_MAX_BYTES {
            return Err(format!(
                "{}: too large for a session header",
                path.display()
            ));
        }
        let mut bytes = Vec::new();
        file.take(HEADER_MAX_BYTES)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    });
    match text {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(value) => Some(value),
            Err(e) => {
                log::warn!("Kiro session header {} is not JSON: {e}", path.display());
                None
            }
        },
        Err(e) => {
            log::warn!("Kiro session header skipped: {e}");
            None
        }
    }
}

fn text_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn read_header(root: &Path, candidate: Candidate) -> StoredSession {
    let header = read_header_file(&candidate.meta, root).unwrap_or(Value::Null);
    let modified = fs::metadata(&candidate.messages)
        .and_then(|m| m.modified())
        .ok()
        .map(DateTime::<Utc>::from);
    let (id_key, cwd, created_key, updated_key, model) = match candidate.store {
        Store::Cli => (
            "session_id",
            text_field(&header, "cwd"),
            "created_at",
            "updated_at",
            header
                .pointer("/session_state/rts_model_state/model_info/model_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        ),
        Store::Sess => (
            "id",
            header
                .get("workspacePaths")
                .and_then(Value::as_array)
                .and_then(|paths| paths.iter().find_map(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            "createdAt",
            "lastModifiedAt",
            text_field(&header, "modelId"),
        ),
    };
    StoredSession {
        locator: candidate.locator,
        actual_id: text_field(&header, id_key).unwrap_or(candidate.stem),
        cwd,
        title: text_field(&header, "title"),
        created: header.get(created_key).and_then(time_value),
        updated: header.get(updated_key).and_then(time_value),
        model,
        modified,
    }
}

// ============================================================================
// Time
// ============================================================================

/// A timestamp as the stores write it: an RFC 3339 string, or a number /
/// numeric string of Unix seconds (the CLI's `meta.timestamp` is a float) or
/// milliseconds (anything from year 5138 in seconds on is read as ms).
pub(super) fn time_value(value: &Value) -> Option<DateTime<Utc>> {
    let number = match value {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => {
            let s = s.trim();
            if let Ok(parsed) = DateTime::parse_from_rfc3339(s) {
                return Some(parsed.with_timezone(&Utc));
            }
            s.parse::<f64>().ok()?
        }
        _ => return None,
    };
    if !number.is_finite() || number < 0.0 {
        return None;
    }
    let millis = if number >= 1e11 {
        number
    } else {
        number * 1000.0
    };
    DateTime::from_timestamp_millis(millis.round() as i64)
}

/// The viewer's ISO format (`ms_to_iso`'s).
pub(super) fn iso(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

// ============================================================================
// Locators
// ============================================================================

/// Where a locator points, validated: names only, in the expected shape.
fn locate(root: &Path, locator: &str) -> Option<Candidate> {
    let segments: Vec<&str> = locator.split('/').collect();
    if !segments.iter().all(|s| is_valid_segment(s)) {
        return None;
    }
    match segments.as_slice() {
        ["cli", stem] => {
            let dir = root.join(CLI_DIR);
            Some(Candidate {
                store: Store::Cli,
                locator: locator.to_string(),
                stem: (*stem).to_string(),
                meta: dir.join(format!("{stem}.json")),
                messages: dir.join(format!("{stem}.jsonl")),
            })
        }
        ["sess", hash, dir_name] if *hash != CLI_DIR && dir_name.starts_with(SESS_PREFIX) => {
            let dir = root.join(hash).join(dir_name);
            Some(Candidate {
                store: Store::Sess,
                locator: locator.to_string(),
                stem: (*dir_name).to_string(),
                meta: dir.join(SESS_META_FILE),
                messages: dir.join(SESS_MESSAGES_FILE),
            })
        }
        _ => None,
    }
}

/// Whether a `kiro://` tail addresses a file-store session.
pub(super) fn is_locator(tail: &str) -> bool {
    tail.starts_with(CLI_LOCATOR) || tail.starts_with(SESS_LOCATOR)
}

pub(super) fn message_source(session_path: &str) -> Option<super::message_source::Version> {
    use super::message_source::Version;
    let root = sessions_root(&kiro_home()?)?;
    let candidate = locate(&root, session_path)?;
    ensure_real_folders(&root, &candidate).ok()?;
    Version::file(candidate.messages)?.optional(candidate.meta)
}

/// Load one session's messages by locator.
pub(super) fn load_messages(kiro_home: &Path, locator: &str) -> Result<Vec<ClaudeMessage>, String> {
    let root = sessions_root(kiro_home).ok_or("Kiro sessions directory not found")?;
    let candidate =
        locate(&root, locator).ok_or_else(|| format!("Invalid Kiro session: {locator}"))?;
    if !is_real_file(&candidate.messages) {
        return Err(format!("Kiro session not found: {locator}"));
    }
    let session = read_header(&root, candidate.clone());
    messages_of(&root, &candidate, &session)
}

/// Messages of an already-listed session.
pub(super) fn messages_for(
    kiro_home: &Path,
    session: &StoredSession,
) -> Result<Vec<ClaudeMessage>, String> {
    let root = sessions_root(kiro_home).ok_or("Kiro sessions directory not found")?;
    let candidate = locate(&root, &session.locator)
        .ok_or_else(|| format!("Invalid Kiro session: {}", session.locator))?;
    messages_of(&root, &candidate, session)
}

fn messages_of(
    root: &Path,
    candidate: &Candidate,
    session: &StoredSession,
) -> Result<Vec<ClaudeMessage>, String> {
    ensure_real_folders(root, candidate)?;
    let fallback = session.last_time().map(iso).unwrap_or_default();
    let model = session.model.as_deref();
    let id = session.actual_id.as_str();
    let mut state = match candidate.store {
        Store::Cli => Converter::new(id, model, fallback, Dialect::Cli),
        Store::Sess => Converter::new(id, model, fallback, Dialect::Sess),
    };
    for_each_line(&candidate.messages, root, |line| state.feed(line))?;
    Ok(state.finish())
}

/// A session's folders below the (canonical) store root must be real folders:
/// a link to another folder inside the root is as unwanted as one leading
/// out. Discovery already skips them; a direct load by address checks here.
fn ensure_real_folders(root: &Path, candidate: &Candidate) -> Result<(), String> {
    let relative = candidate
        .messages
        .parent()
        .and_then(|folder| folder.strip_prefix(root).ok())
        .ok_or_else(|| format!("{}: outside the Kiro sessions root", candidate.locator))?;
    let mut folder = root.to_path_buf();
    for part in relative.components() {
        folder.push(part);
        if !is_real_dir(&folder) {
            return Err(format!(
                "{}: not a regular folder (a link is never followed)",
                folder.display()
            ));
        }
    }
    Ok(())
}

/// Stream the non-empty lines of a transcript, opened without following a
/// link and capped; bytes that are not UTF-8 are replaced.
fn for_each_line(path: &Path, root: &Path, mut each: impl FnMut(&str)) -> Result<(), String> {
    let (file, meta) = open_session_file(path, root)?;
    if meta.len() > MESSAGES_MAX_BYTES {
        log::warn!(
            "Kiro transcript {} is larger than {MESSAGES_MAX_BYTES} bytes; the rest is not read",
            path.display()
        );
    }
    let mut reader = BufReader::new(file.take(MESSAGES_MAX_BYTES));
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let read = reader
            .read_until(b'\n', &mut buf)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if read == 0 {
            return Ok(());
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim();
        if !line.is_empty() {
            each(line);
        }
    }
}

// ============================================================================
// Conversion
// ============================================================================

#[derive(Clone, Copy)]
enum Dialect {
    Cli,
    Sess,
}

/// Which side the message being assembled belongs to (`sess_` events arrive
/// one block at a time and are merged into messages).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Assistant,
    ToolResults,
}

struct Pending {
    side: Side,
    uuid: String,
    timestamp: String,
    blocks: Vec<Value>,
}

/// Turns transcript lines into viewer messages, in order.
struct Converter<'a> {
    session_id: &'a str,
    model: Option<&'a str>,
    dialect: Dialect,
    messages: Vec<ClaudeMessage>,
    seen: HashSet<String>,
    /// The latest timestamp seen; events without one take it.
    clock: String,
    pending: Option<Pending>,
    next_tool: usize,
    /// Ids of CLI tool calls not answered yet, for a result that names none.
    open_tools: Vec<String>,
}

impl<'a> Converter<'a> {
    fn new(
        session_id: &'a str,
        model: Option<&'a str>,
        fallback: String,
        dialect: Dialect,
    ) -> Self {
        Self {
            session_id,
            model,
            dialect,
            messages: Vec::new(),
            seen: HashSet::new(),
            clock: fallback,
            pending: None,
            next_tool: 0,
            open_tools: Vec::new(),
        }
    }

    fn feed(&mut self, line: &str) {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return;
        };
        match self.dialect {
            Dialect::Cli => self.cli_event(&event),
            Dialect::Sess => self.sess_event(&event),
        }
    }

    fn finish(mut self) -> Vec<ClaudeMessage> {
        self.flush();
        self.messages
    }

    /// A uuid not used by an earlier message of this session.
    fn unique(&mut self, base: String) -> String {
        let mut candidate = base.clone();
        let mut n = 1;
        while !self.seen.insert(candidate.clone()) {
            n += 1;
            candidate = format!("{base}-{n}");
        }
        candidate
    }

    fn push(&mut self, uuid: String, timestamp: String, role: &str, blocks: Vec<Value>) {
        if blocks.is_empty() {
            return;
        }
        let uuid = self.unique(uuid);
        let model = (role == "assistant")
            .then(|| self.model.map(str::to_string))
            .flatten();
        self.messages.push(build_provider_message(
            PROVIDER,
            uuid,
            self.session_id,
            timestamp,
            role,
            Some(role),
            Some(Value::Array(blocks)),
            model,
        ));
    }

    fn generated_id(&self, role: &str) -> String {
        format!("{}-{role}-{}", self.session_id, self.messages.len())
    }

    // ---- CLI store: one event per message ---------------------------------

    fn cli_event(&mut self, event: &Value) {
        let kind = event.get("kind").and_then(Value::as_str).unwrap_or("");
        let data = event.get("data").unwrap_or(&Value::Null);
        let timestamp = data
            .pointer("/meta/timestamp")
            .and_then(time_value)
            .map(iso);
        if let Some(ts) = &timestamp {
            self.clock.clone_from(ts);
        }
        let when = timestamp.unwrap_or_else(|| self.clock.clone());
        let parts = data
            .get("content")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let message_id = data
            .get("message_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());

        match kind {
            "Prompt" => {
                let blocks = text_blocks(parts);
                let uuid = message_id.map_or_else(|| self.generated_id("user"), str::to_string);
                self.push(uuid, when, "user", blocks);
            }
            "AssistantMessage" => {
                let mut blocks = Vec::new();
                for part in parts {
                    match part.get("kind").and_then(Value::as_str) {
                        Some("text") => blocks.extend(text_block(part.get("data"))),
                        Some("toolUse") => {
                            let call = cli_tool_use(part.get("data"));
                            if let Some(id) = call["id"].as_str().filter(|id| !id.is_empty()) {
                                self.open_tools.push(id.to_string());
                            }
                            blocks.push(call);
                        }
                        _ => {}
                    }
                }
                let uuid =
                    message_id.map_or_else(|| self.generated_id("assistant"), str::to_string);
                self.push(uuid, when, "assistant", blocks);
            }
            "ToolResults" => {
                let mut blocks: Vec<Value> = Vec::new();
                for part in parts
                    .iter()
                    .filter(|part| part.get("kind").and_then(Value::as_str) == Some("toolResult"))
                {
                    let result = cli_tool_result(part.get("data"));
                    if let Some(id) = result["tool_use_id"].as_str() {
                        self.open_tools.retain(|open| open != id);
                    }
                    blocks.push(result);
                }
                if blocks.is_empty() {
                    blocks.extend(self.cli_text_result(parts, data.get("results")));
                }
                let uuid = message_id.map_or_else(|| self.generated_id("user"), str::to_string);
                self.push(uuid, when, "user", blocks);
            }
            "Clear" => self.push_clear(message_id, when),
            _ => {}
        }
    }

    /// A `ToolResults` event in the other shape the pinned codeburn fixture
    /// shows: plain `text` parts, and a `results` map keyed by tool-use id
    /// (values opaque). The text is the output; it is tied to a call only when
    /// that is unambiguous: the map's single key, else the single call still
    /// unanswered.
    fn cli_text_result(&mut self, parts: &[Value], results: Option<&Value>) -> Option<Value> {
        let text = parts
            .iter()
            .filter(|part| part.get("kind").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("data").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        if text.is_empty() {
            return None;
        }
        let keys: Vec<&String> = results
            .and_then(Value::as_object)
            .map(|map| map.keys().collect())
            .unwrap_or_default();
        let id = match (keys.as_slice(), self.open_tools.as_slice()) {
            ([only], _) => (*only).clone(),
            ([], [only]) => only.clone(),
            _ => String::new(),
        };
        // Each key of `results` is a call this event delivers a result for
        // (the fixture keys it by tool-use id), so it is answered whether or
        // not the text can be tied to it.
        self.open_tools
            .retain(|open| *open != id && !keys.contains(&open));
        Some(json!({"type": "tool_result", "tool_use_id": id, "content": text}))
    }

    /// The `/clear` marker, shown as a local-command notice.
    fn push_clear(&mut self, message_id: Option<&str>, when: String) {
        let uuid = message_id.map_or_else(|| self.generated_id("clear"), str::to_string);
        let uuid = self.unique(uuid);
        let mut note = build_provider_message(
            PROVIDER,
            uuid,
            self.session_id,
            when,
            "system",
            Some("system"),
            Some(Value::String("/clear".to_string())),
            None,
        );
        note.subtype = Some("local_command".to_string());
        note.level = Some("info".to_string());
        self.messages.push(note);
    }

    // ---- sess_ store: events merged into messages -------------------------

    fn flush(&mut self) {
        if let Some(pending) = self.pending.take() {
            let role = match pending.side {
                Side::Assistant => "assistant",
                Side::ToolResults => "user",
            };
            self.push(pending.uuid, pending.timestamp, role, pending.blocks);
        }
    }

    fn add_block(&mut self, side: Side, uuid: String, timestamp: String, block: Value) {
        if self.pending.as_ref().is_some_and(|p| p.side != side) {
            self.flush();
        }
        self.pending
            .get_or_insert_with(|| Pending {
                side,
                uuid,
                timestamp,
                blocks: Vec::new(),
            })
            .blocks
            .push(block);
    }

    fn sess_event(&mut self, event: &Value) {
        let timestamp = event.get("timestamp").and_then(time_value).map(iso);
        if let Some(ts) = &timestamp {
            self.clock.clone_from(ts);
        }
        let when = timestamp.unwrap_or_else(|| self.clock.clone());
        let event_id = event
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let uuid =
            |this: &Self, role: &str| event_id.clone().unwrap_or_else(|| this.generated_id(role));

        let Some(payload) = event.get("payload").filter(|p| p.is_object()) else {
            // Flat lines (`{"role": "user" | "assistant", "content": "…"}`).
            let role = event.get("role").and_then(Value::as_str);
            if let (Some(role @ ("user" | "assistant")), Some(text)) =
                (role, event.get("content").and_then(Value::as_str))
            {
                self.flush();
                let blocks = text_block(Some(&Value::String(text.to_string())))
                    .into_iter()
                    .collect();
                let id = uuid(self, role);
                self.push(id, when, role, blocks);
            }
            return;
        };

        match payload.get("type").and_then(Value::as_str).unwrap_or("") {
            "user" => {
                self.flush();
                let blocks = text_block(payload.get("content")).into_iter().collect();
                let id = uuid(self, "user");
                self.push(id, when, "user", blocks);
            }
            "assistant" => {
                let Some(text) = payload
                    .get("content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    return;
                };
                let block =
                    if payload.get("operationType").and_then(Value::as_str) == Some("Reasoning") {
                        json!({"type": "thinking", "thinking": text})
                    } else {
                        json!({"type": "text", "text": text})
                    };
                let id = uuid(self, "assistant");
                self.add_block(Side::Assistant, id, when, block);
            }
            "tool_call" => {
                self.next_tool += 1;
                let fallback_id = format!("{}-tool-{}", self.session_id, self.next_tool);
                let block = sess_tool_use(payload, fallback_id);
                let id = uuid(self, "assistant");
                self.add_block(Side::Assistant, id, when, block);
            }
            "tool_result" => {
                let block = sess_tool_result(payload);
                let id = uuid(self, "user");
                self.add_block(Side::ToolResults, id, when, block);
            }
            "turn_start" | "turn_end" => self.flush(),
            // session_metadata, usage_summary, session_start, …: no message.
            _ => {}
        }
    }
}

fn text_block(data: Option<&Value>) -> Option<Value> {
    let text = data?.as_str()?;
    (!text.is_empty()).then(|| json!({"type": "text", "text": text}))
}

/// `{"kind": "text", "data": "…"}` parts as text blocks; other kinds are not
/// shown.
fn text_blocks(parts: &[Value]) -> Vec<Value> {
    parts
        .iter()
        .filter(|part| part.get("kind").and_then(Value::as_str) == Some("text"))
        .filter_map(|part| text_block(part.get("data")))
        .collect()
}

fn cli_tool_use(data: Option<&Value>) -> Value {
    let data = data.unwrap_or(&Value::Null);
    json!({
        "type": "tool_use",
        "id": data.get("toolUseId").and_then(Value::as_str).unwrap_or(""),
        "name": data.get("name").and_then(Value::as_str).unwrap_or("unknown"),
        "input": data
            .get("input")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new())),
    })
}

/// A `toolResult` part: its `text` entries as they are, its `json` entries as
/// JSON text, one per line; `status: "error"` marks a failed call.
fn cli_tool_result(data: Option<&Value>) -> Value {
    let data = data.unwrap_or(&Value::Null);
    let text = data
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(
            |entry| match (entry.get("kind").and_then(Value::as_str), entry.get("data")) {
                (Some("text"), Some(Value::String(text))) => Some(text.clone()),
                (Some("text" | "json"), Some(other)) if !other.is_null() => Some(other.to_string()),
                _ => None,
            },
        )
        .collect::<Vec<_>>()
        .join("\n");
    let mut block = json!({
        "type": "tool_result",
        "tool_use_id": data.get("toolUseId").and_then(Value::as_str).unwrap_or(""),
        "content": text,
    });
    if data
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("error"))
    {
        block["is_error"] = Value::Bool(true);
    }
    block
}

/// Payload fields of a `tool_call` that are identity, not arguments.
const TOOL_CALL_META: [&str; 5] = ["type", "toolName", "name", "toolCallId", "executionId"];

/// A `tool_call` payload. Its argument field is not documented by the
/// community parsers, so the input is whatever else the payload carries
/// (nothing is invented; an empty object when there is nothing).
fn sess_tool_use(payload: &Value, fallback_id: String) -> Value {
    let name = ["toolName", "name"]
        .iter()
        .find_map(|key| payload.get(*key).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let id = payload
        .get("toolCallId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or(fallback_id, str::to_string);
    let input: Map<String, Value> = payload
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| !TOOL_CALL_META.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    json!({"type": "tool_use", "id": id, "name": name, "input": Value::Object(input)})
}

/// A `tool_result` payload: `content` is a string in observed logs; anything
/// else is shown as JSON text. `success: false` marks a failed call.
fn sess_tool_result(payload: &Value) -> Value {
    let content = match payload.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    let mut block = json!({
        "type": "tool_result",
        "tool_use_id": payload.get("toolCallId").and_then(Value::as_str).unwrap_or(""),
        "content": content,
    });
    if payload.get("success").and_then(Value::as_bool) == Some(false) {
        block["is_error"] = Value::Bool(true);
    }
    block
}
