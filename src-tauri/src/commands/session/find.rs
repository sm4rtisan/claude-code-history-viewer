//! In-session find over unloaded pages. Retain a bounded, case-folded
//! projection in the backend; only UUIDs, indices and occurrence counts cross
//! IPC. The full-session loader stays available for export.

mod blocks;
mod text;

use self::blocks::Blocks;
use self::text::Text;
use super::{
    index_cache::{BuildLocks, IndexCache},
    parse_viewer_line, prompt_history, resolve_session_chain,
};
use crate::commands::stats::session_files::{self, FileVersion, HistorySnapshot};
use crate::models::tool_results::ToolOwners;
use crate::models::ClaudeMessage;
use crate::providers::codex;
use crate::utils::find_line_starts;
use memchr::memmem::Finder;
use memmap2::Mmap;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

const CACHE_BYTES: usize = 16 * 1024 * 1024;
const BATCH_BYTES: usize = 2 * 1024 * 1024;
#[derive(Clone)]
enum Entry {
    Ready(Arc<Projection>),
    // On the next keystroke stream this exact version immediately, without
    // first building and compressing a cache entry known not to fit.
    TooLarge,
}

static CACHE: LazyLock<Mutex<IndexCache<Key, Entry>>> =
    LazyLock::new(|| Mutex::new(IndexCache::new(8, CACHE_BYTES)));
static READERS: BuildLocks = BuildLocks::new();

#[derive(Clone, Copy, Debug, Default, Deserialize, Hash, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SessionSearchField {
    #[default]
    Content,
    ToolId,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionSearchHit {
    pub message_uuid: String,
    pub message_index: usize,
    pub match_count: usize,
}

#[derive(Hash, PartialEq, Eq)]
struct Key {
    codex: bool,
    field: SessionSearchField,
    files: Vec<(PathBuf, FileVersion)>,
}

struct Projection {
    rows: Box<[Row]>,
    blocks: Blocks,
}

struct Row {
    uuid: Box<str>,
    sidechain: bool,
    system: bool,
    packed_len: u32,
    text: Text,
    // Nonzero only for an oversized, request-local projection.
    consumed: usize,
}

struct Builder<'a> {
    rows: Vec<Row>,
    blocks: Blocks,
    owners: ToolOwners,
    suffixes: HashMap<usize, Text>,
    query: Finder<'a>,
    field: SessionSearchField,
    cost: usize,
    budget: usize,
}

impl<'a> Builder<'a> {
    fn new(query: &'a str, field: SessionSearchField, budget: usize) -> Self {
        Self {
            rows: Vec::new(),
            blocks: Blocks::default(),
            owners: ToolOwners::default(),
            suffixes: HashMap::new(),
            query: Finder::new(query.as_bytes()),
            field,
            cost: 0,
            budget,
        }
    }

    /// If a projection grows too large for the LRU, release text as we
    /// count it. Never drop a hit or silently truncate the oldest rows.
    fn account(&mut self, row: usize, bytes: usize) {
        if self.cost <= self.budget {
            self.cost += bytes;
            if self.cost > self.budget && self.budget >= 256 * 1024 {
                self.cost = self
                    .cost
                    .saturating_sub(self.blocks.compact(&mut self.rows, &self.suffixes));
            }
            if self.cost > self.budget {
                for (i, entry) in self.rows.iter_mut().enumerate() {
                    entry.consumed = entry
                        .text
                        .consume(&self.query, self.suffixes.contains_key(&i));
                }
            }
        } else {
            let entry = &mut self.rows[row];
            entry.consumed += entry
                .text
                .consume(&self.query, self.suffixes.contains_key(&row));
        }
    }

    fn push(&mut self, mut message: ClaudeMessage) {
        // Join before filtering or choosing a branch, exactly like
        // load_provider_messages followed by the display filters.
        let mut moved = Vec::new();
        let merged = self.owners.move_results(&mut message, |row, block| {
            moved.push((row, Text::result(self.field, &block)));
        });
        for (row, text) in moved {
            let before = self.rows[row].text.bytes();
            self.rows[row].text.append(text);
            self.account(row, self.rows[row].text.bytes().saturating_sub(before));
        }
        if merged {
            return;
        }

        let i = self.rows.len();
        let mut text = Text::content(self.field, &message);
        let suffix = Text::suffix(self.field, &message);
        let mut bytes = size_of::<Row>() + message.uuid.len();
        if self.owners.remember(&message, i) {
            bytes += suffix.bytes();
            self.suffixes.insert(i, suffix);
        } else {
            text.append(suffix);
        }
        bytes += text.bytes();
        self.rows.push(Row {
            uuid: message.uuid.into_boxed_str(),
            sidechain: message.is_sidechain.unwrap_or(false),
            system: hidden_system_type(&message.message_type),
            packed_len: 0,
            text,
            consumed: 0,
        });
        self.account(i, bytes);
    }

    fn finish(mut self) -> (Arc<Projection>, Option<usize>) {
        for (i, suffix) in self.suffixes.drain() {
            self.rows[i].text.append(suffix);
        }
        let bytes = (self.cost <= self.budget).then(|| {
            self.blocks.bytes()
                + self.rows.len() * size_of::<Row>()
                + self
                    .rows
                    .iter()
                    .map(|row| row.uuid.len() + row.text.bytes())
                    .sum::<usize>()
        });
        (
            Arc::new(Projection {
                rows: self.rows.into_boxed_slice(),
                blocks: self.blocks,
            }),
            bytes,
        )
    }
}

impl HistorySnapshot {
    #[allow(unsafe_code)]
    fn claude_rows(&self, out: &mut Builder<'_>) -> Result<(), String> {
        // SAFETY: a short-lived read-only view of the opened regular file.
        let data = unsafe { Mmap::map(&self.file) }.map_err(|e| e.to_string())?;
        let data = session_files::snapshot_slice(&data, self.limit())?;
        let starts = find_line_starts(data);
        let mut first = 0;
        while first < starts.len() {
            let mut end = first + 1;
            while end < starts.len()
                && end - first < 512
                && starts[end] - starts[first] < BATCH_BYTES
            {
                end += 1;
            }
            // Parse the same lines as the full viewer, in bounded batches.
            // Timestamps have no effect on text or position.
            let batch: Vec<_> = (first..end)
                .into_par_iter()
                .map_init(Vec::new, |scratch, i| {
                    let start = starts[i];
                    let stop = starts.get(i + 1).map_or(data.len(), |e| e - 1);
                    if start >= stop {
                        return None;
                    }
                    parse_viewer_line(&self.path, start, &data[start..stop], scratch)
                })
                .collect();
            for message in batch.into_iter().flatten() {
                out.push(message);
            }
            first = end;
        }
        Ok(())
    }
}

fn projection(
    provider: &str,
    path: &str,
    query: &str,
    field: SessionSearchField,
) -> Result<Arc<Projection>, String> {
    let codex = match provider {
        "claude" => false,
        "codex" | "openinterpreter" => true,
        _ => return Err("Unsupported session search provider".into()),
    };
    if !codex && prompt_history::is_session_path(path) {
        let mut out = Builder::new(query, field, 0);
        for msg in prompt_history::load_messages(path)? {
            out.push(msg);
        }
        return Ok(out.finish().0);
    }
    if !codex && Path::new(path).extension().and_then(|s| s.to_str()) != Some("jsonl") {
        return Err("Expected a session JSONL file".into());
    }
    let _reading = READERS.acquire(Path::new(path));
    for attempt in 0..2 {
        let paths = if provider == "openinterpreter" {
            vec![crate::providers::openinterpreter::rollout_path(path)?]
        } else if codex {
            vec![codex::search_rollout_path(path)?]
        } else {
            resolve_session_chain(Path::new(path))
        };
        let count = paths.len();
        let mut sources = Vec::with_capacity(count);
        for (i, path) in paths.into_iter().enumerate() {
            match HistorySnapshot::open(path, attempt > 0) {
                Ok(source) => sources.push(source),
                Err(error) if i + 1 == count => return Err(error),
                Err(_) => {} // A predecessor can rotate before the leaf.
            }
        }
        let key = sources
            .iter()
            .map(|s| Some((s.path.clone(), s.version?)))
            .collect::<Option<Vec<_>>>()
            .map(|files| Key {
                codex,
                field,
                files,
            });
        let cached = key.as_ref().and_then(|key| {
            CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(key)
                .cloned()
        });
        let path_bytes = key.as_ref().map_or(0, |key| {
            key.files
                .iter()
                .map(|(p, _)| p.as_os_str().len() + size_of::<(PathBuf, FileVersion)>())
                .sum()
        });
        let budget = match cached {
            Some(Entry::Ready(rows)) => {
                if sources.iter().all(HistorySnapshot::readable) {
                    return Ok(rows);
                }
                continue;
            }
            Some(Entry::TooLarge) => 0,
            None => CACHE_BYTES.saturating_sub(path_bytes),
        };
        let mut out = Builder::new(query, field, budget);
        for (i, source) in sources.iter().enumerate() {
            if codex {
                codex::visit_search_messages(&source.path, &source.file, source.limit(), |msg| {
                    out.push(msg);
                })?;
            } else if let Err(err) = source.claude_rows(&mut out) {
                if i + 1 == sources.len() {
                    return Err(err);
                }
            }
        }
        let stable = sources.iter().all(HistorySnapshot::unchanged);
        if !stable && !sources.iter().all(HistorySnapshot::readable) {
            continue;
        }
        let (rows, cost) = out.finish();
        if let Some(key) = key.filter(|_| stable) {
            let (entry, bytes) = match cost {
                Some(bytes) if bytes <= budget => (Entry::Ready(rows.clone()), bytes),
                _ => (Entry::TooLarge, 0),
            };
            CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .put(key, entry, bytes + path_bytes);
        }
        return Ok(rows);
    }
    Err("Session changed during search".into())
}

pub(in crate::commands) fn hidden_system_type(kind: &str) -> bool {
    matches!(
        kind,
        "queue-operation" | "progress" | "file-history-snapshot"
    )
}

fn merged_text(row: &ClaudeMessage, field: SessionSearchField) -> Text {
    let mut text = Text::content(field, row);
    text.append(Text::suffix(field, row));
    text
}

/// Use the same normalization for plain rows and compact blocks.
pub(in crate::commands) fn append_search_text(
    buf: &mut Vec<u8>,
    row: &ClaudeMessage,
    field: SessionSearchField,
) -> usize {
    let text = merged_text(row, field);
    let bytes = text.as_str().as_bytes();
    buf.extend_from_slice(bytes);
    bytes.len()
}

/// Optional per-transcript content. The window cache reserves the budget
/// before admission. The index dies with its exact rows, not with a query.
/// Tool-ID searches never read the folded content column.
pub(crate) struct ContentIndex {
    budget: usize,
    texts: OnceLock<Option<Box<[Text]>>>,
}

impl ContentIndex {
    pub fn new(budget: usize) -> Self {
        Self {
            budget,
            texts: OnceLock::new(),
        }
    }

    fn get(&self, rows: &[ClaudeMessage]) -> Option<&[Text]> {
        self.texts
            .get_or_init(|| {
                use std::sync::atomic::{AtomicUsize, Ordering};
                let bytes = rows.len() * size_of::<Text>();
                if bytes > self.budget {
                    return None;
                }
                let used = AtomicUsize::new(bytes);
                rows.par_iter()
                    .with_min_len(128)
                    .map(|row| {
                        let text = merged_text(row, SessionSearchField::Content);
                        let cost = text.bytes();
                        (used.fetch_add(cost, Ordering::Relaxed) + cost <= self.budget)
                            .then_some(text)
                    })
                    .collect::<Option<Vec<_>>>()
                    .map(Vec::into_boxed_slice)
            })
            .as_deref()
    }
}

/// These are already the display rows, including tool results moved to the
/// owning call. Fold content once when it fits and otherwise search one
/// row at a time. Do not apply the merge a second time.
pub(in crate::commands) fn find_in_messages(
    messages: &[ClaudeMessage],
    index: Option<&ContentIndex>,
    query: &str,
    field: SessionSearchField,
    exclude_sidechain: bool,
    show_system: bool,
    hidden: &HashSet<String>,
) -> Vec<SessionSearchHit> {
    let folded = index
        .filter(|_| field == SessionSearchField::Content)
        .and_then(|index| index.get(messages));
    let visible: Vec<_> = messages
        .iter()
        .enumerate()
        .filter(|(_, msg)| {
            !(exclude_sidechain && msg.is_sidechain.unwrap_or(false)
                || !show_system && hidden_system_type(&msg.message_type)
                || hidden.contains(&msg.uuid))
        })
        .collect();
    let finder = Finder::new(query.as_bytes());
    visible
        .par_iter()
        .with_min_len(128)
        .enumerate()
        .rev()
        .filter_map(|(i, &(position, msg))| {
            let local;
            let text = if let Some(texts) = folded {
                &texts[position]
            } else {
                local = merged_text(msg, field);
                &local
            };
            let count = finder.find_iter(text.as_str().as_bytes()).count();
            (count > 0).then(|| SessionSearchHit {
                message_uuid: msg.uuid.clone(),
                message_index: i,
                match_count: count,
            })
        })
        .collect()
}

fn matches(
    rows: &Projection,
    query: &str,
    exclude_sidechain: bool,
    show_system: bool,
    hidden: &HashSet<String>,
) -> Result<Vec<SessionSearchHit>, String> {
    let mut hits = Vec::new();
    let finder = Finder::new(query.as_bytes());
    let mut reader = rows.blocks.reader();
    let mut index = 0;
    for row in &rows.rows {
        let text = reader.read(row)?;
        if exclude_sidechain && row.sidechain
            || !show_system && row.system
            || hidden.contains(row.uuid.as_ref())
        {
            continue;
        }
        let count = row.consumed + finder.find_iter(text).count();
        if count > 0 {
            hits.push(SessionSearchHit {
                message_uuid: row.uuid.to_string(),
                message_index: index,
                match_count: count,
            });
        }
        index += 1;
    }
    hits.reverse();
    Ok(hits)
}

#[tauri::command]
pub async fn search_session_messages(
    provider: String,
    session_path: String,
    query: String,
    filter_type: Option<SessionSearchField>,
    exclude_sidechain: Option<bool>,
    show_system_messages: Option<bool>,
    hidden_uuids: Option<Vec<String>>,
) -> Result<Vec<SessionSearchHit>, String> {
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }
    if session_path.trim().is_empty() || session_path.contains('\0') {
        return Err("Invalid session path".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let query = query.to_lowercase();
        let field = filter_type.unwrap_or_default();
        let exclude = exclude_sidechain.unwrap_or(false);
        let show_system = show_system_messages.unwrap_or(false);
        let hidden = hidden_uuids.unwrap_or_default().into_iter().collect();
        if matches!(provider.as_str(), "claude" | "codex" | "openinterpreter") {
            let rows = projection(&provider, &session_path, &query, field)?;
            return matches(&rows, &query, exclude, show_system, &hidden);
        }
        crate::commands::multi_provider::window::read(
            &provider,
            &session_path,
            0,
            |rows| {
                find_in_messages(
                    &rows.messages,
                    rows.index.as_deref(),
                    &query,
                    field,
                    exclude,
                    show_system,
                    &hidden,
                )
            },
            |packed, _| packed.find(&query, field, exclude, show_system, &hidden),
        )
    })
    .await
    .map_err(|e| format!("Task join error: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn merged_search_uses_visible_indices_and_the_tools_result_before_the_suffix() {
        let mut side = message("branch", "user", json!("reply"));
        side.is_sidechain = Some(true);
        let mut tool = message(
            "tool",
            "assistant",
            json!([
                {"type":"tool_use", "name":"Read","id":"tool-A"},
                {"type":"tool_result","content":"reply", "tool_use_id":"tool-A"}
            ]),
        );
        tool.tool_use = Some(json!({"name":"Next"}));
        let rows = [
            message("hidden", "user", json!("reply")),
            message("progress", "progress", json!("reply")),
            side,
            message("first", "user", json!("reply and reply")),
            tool,
        ];
        let hidden = HashSet::from(["hidden".to_owned()]);
        let index = ContentIndex::new(2048);
        let no_space = ContentIndex::new(1);
        let search = |q: &str, field| {
            let expected = find_in_messages(&rows, None, q, field, true, false, &hidden);
            for cache in [&index, &no_space] {
                let actual = find_in_messages(&rows, Some(cache), q, field, true, false, &hidden);
                assert_eq!(actual, expected);
            }
            expected
        };
        let hits = search("reply", SessionSearchField::Content);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].message_uuid, "tool");
        assert_eq!(hits[0].message_index, 1);
        assert_eq!(hits[1].message_index, 0);
        assert_eq!(hits[1].match_count, 2);
        assert_eq!(search("reply next", SessionSearchField::Content).len(), 1);
        let ids = search("tool-a", SessionSearchField::ToolId);
        assert_eq!(ids[0].message_uuid, "tool");
        assert_eq!(ids[0].match_count, 2);
        assert!(index.get(&rows).is_some());
        assert!(no_space.get(&rows).is_none());
    }

    fn message(uuid: &str, kind: &str, content: Value) -> ClaudeMessage {
        ClaudeMessage {
            uuid: uuid.into(),
            message_type: kind.into(),
            content: Some(content),
            ..Default::default()
        }
    }

    fn mixed() -> Vec<ClaudeMessage> {
        let tool = json!({"type":"tool_use","name":"Read","id":"id-x","input":{"path":"head"}});
        let mut first = message("first", "assistant", json!([tool]));
        first.tool_use = Some(tool.clone());
        let mut second = message("second", "assistant", json!([tool]));
        second.tool_use = Some(tool);
        let mut hidden = message("hidden", "assistant", json!("head"));
        hidden.is_sidechain = Some(true);
        vec![
            first,
            hidden,
            message(
                "result",
                "user",
                json!([{"type":"tool_result","tool_use_id":"id-x","content":"다음 tail"}]),
            ),
            message("progress", "progress", json!("head")),
            second,
            message(
                "mixed",
                "user",
                json!([
                {"type":"tool_result","tool_use_id":"id-x","content":"other head"},
                {"type":"tool_result","tool_use_id":"missing","content":"head"},
                {"type":"text","text":"한글 headhead"}]),
            ),
            message(
                "extra",
                "user",
                json!([{"type":"tool_result","tool_use_id":"id-x","content":"end"}]),
            ),
        ]
    }

    #[test]
    fn streamed_and_cached_match_across_boundaries_and_reused_ids() {
        use SessionSearchField::{Content, ToolId};
        for (field, query, expected) in [
            (
                Content,
                "head",
                vec![("mixed", 2, 3), ("second", 1, 2), ("first", 0, 1)],
            ),
            (Content, "head 다음", vec![("first", 0, 1)]),
            (Content, "다음 tail read", vec![("first", 0, 1)]),
            (Content, "head end read", vec![("second", 1, 1)]),
            (Content, "head head", vec![]),
            (ToolId, "id-x", vec![("second", 1, 4), ("first", 0, 3)]),
            (ToolId, "id-x id-x", vec![("second", 1, 2), ("first", 0, 1)]),
            (ToolId, "missing", vec![("mixed", 2, 1)]),
        ] {
            for limit in [0, 100, 260, 440, usize::MAX] {
                let mut out = Builder::new(query, field, limit);
                for message in mixed() {
                    out.push(message);
                }
                let (rows, weight) = out.finish();
                if limit == 0 {
                    assert!(weight.is_none());
                }
                if limit == usize::MAX {
                    assert!(weight.is_some());
                }
                let result = matches(&rows, query, true, false, &HashSet::new()).unwrap();
                assert_eq!(
                    result
                        .iter()
                        .map(|hit| (
                            hit.message_uuid.as_str(),
                            hit.message_index,
                            hit.match_count
                        ))
                        .collect::<Vec<_>>(),
                    expected,
                    "{field:?} {query} {limit}"
                );
            }
        }
    }

    #[test]
    fn compressed_cache_advances_over_hidden_rows_and_preserves_late_tool_links() {
        let mut source = mixed();
        let mut builder = Builder::new("head", SessionSearchField::Content, 512 * 1024);
        builder.push(source.remove(0));
        for i in 0..1000 {
            let mut item = message(
                &format!("m-{i}"),
                "user",
                json!(format!("head {} end", "가".repeat(900))),
            );
            item.is_sidechain = Some(i % 3 == 0);
            builder.push(item);
        }
        for rest in source {
            builder.push(rest);
        }
        let (projection, size) = builder.finish();
        assert!(size.unwrap() < 512 * 1024);
        assert!(projection.blocks.bytes() > 0);
        let hidden = HashSet::from(["m-2".to_owned(), "m-7".to_owned()]);
        let found = matches(&projection, "head", true, false, &hidden).unwrap();
        assert_eq!(found.len(), 667);
        assert_eq!(found[0].message_index, 666);
        assert_eq!(found[2].message_uuid, "m-998");
        assert_eq!(found.last().unwrap().message_uuid, "first");
        let cross = matches(&projection, "head 다음", true, false, &hidden).unwrap();
        assert_eq!(cross.len(), 1);
        assert_eq!(cross[0].message_uuid, "first");
        let other = matches(&projection, "가 end", true, true, &hidden).unwrap();
        assert_eq!(other.len(), 664);
        assert_eq!(other[0].message_index, 664);
    }

    #[test]
    fn incompressible_tool_row_spills_without_losing_earlier_blocks() {
        let mut out = Builder::new("abc", SessionSearchField::Content, 256 * 1024);
        for _ in 0..300 {
            out.push(message("past", "user", json!("abc".repeat(350))));
        }
        out.push(message(
            "end",
            "assistant",
            json!([{"type":"tool_use","id":"t","name":"abc"}]),
        ));
        out.push(message(
            "result",
            "user",
            json!([{"type":"tool_result","tool_use_id":"t","content":"abc".repeat(100_000)}]),
        ));
        let (projection, size) = out.finish();
        assert!(size.is_none());
        assert!(projection.blocks.bytes() > 0);
        let hits = matches(&projection, "abc", true, false, &HashSet::new()).unwrap();
        assert_eq!(hits.len(), 301);
        assert_eq!(hits[0].match_count, 100_001);
        assert!(hits[1..].iter().all(|h| h.match_count == 350));
    }

    #[test]
    fn text_contract_respects_utf16_budgets_and_opaque_fields() {
        let message = message(
            "id",
            "assistant",
            json!([
                {"type":"text","text":format!("{}ignored","🦀".repeat(5000))},
                {"type":"thinking","thinking":"생각"},
                {"type":"image","text":"ignored","source":{"data":"ignored"}},
                {"type":"tool_use","input":{"secretKey":[false,1.0,{"nested":format!("{}ignored","가".repeat(4994))}]}},
                {"type":"web_search_tool_result","content":[{"title":"제목","url":"주소","encrypted_content":"ignored"}]},
                {"type":"mcp_tool_result","content":{"text":"reply","uri":"resource"}},
                {"type":"text_editor_code_execution_tool_result","content":{"type":"text_editor_code_execution_str_replace_result","lines":["EDIT",42],"error_message":"Error"}},
                {"type":"tool_search_tool_result","content":{"type":"tool_search_tool_search_result","tool_references":[{"type":"tool_reference","tool_name":"tool"}]}},
                {"type":"document","title":"doc","context":"context","source":{"type":"text","data":"DATA"}},
            ]),
        );
        let text = Text::content(SessionSearchField::Content, &message);
        assert_eq!(
            text.as_str(),
            format!(
                "{} 생각 false 1 {} 제목 주소 reply resource edit error tool doc context data",
                "🦀".repeat(5000),
                "가".repeat(4994)
            )
        );
    }

    #[test]
    fn input_uses_javascript_number_formatting_and_array_index_order() {
        let message = message(
            "id",
            "assistant",
            json!([{"type":"tool_use",
            "input":{"10":"tenth","2":"second","1":"first","name":[1.0,1e-7,1e23,false]}}]),
        );
        let text = Text::content(SessionSearchField::Content, &message);
        assert_eq!(text.as_str(), "first second tenth 1 1e-7 1e+23 false");
    }

    #[test]
    fn cache_checks_every_source_in_the_chain_and_never_reuses_old_rows_after_replacement() {
        let dir = TempDir::new().unwrap();
        let parent = dir.path().join("parent.jsonl");
        let leaf = dir.path().join("leaf.jsonl");
        let parent_text = |s: &str| {
            json!({"uuid":"parent-id","type":"user","sessionId":"parent","message":{"role":"user","content":s}}).to_string()
        };
        let boundary = json!({"uuid":"boundary","sessionId":"leaf","type":"system","subtype":"compact_boundary","logicalParentUuid":"parent-id","compactMetadata":{"warning":"missing prefix"}});
        let last = json!({"uuid":"end","sessionId":"leaf","type":"user","message":{"role":"user","content":"other"}});
        fs::write(&parent, parent_text("α")).unwrap();
        fs::write(&leaf, format!("\n{boundary}\n{{broken}}\r\n{last}")).unwrap();
        let read = || {
            projection(
                "claude",
                leaf.to_str().unwrap(),
                "α",
                SessionSearchField::Content,
            )
            .unwrap()
        };
        let first = read();
        assert_eq!(first.rows.len(), 3);
        assert!(Arc::ptr_eq(&first, &read()));
        let hit = matches(&first, "missing", true, false, &HashSet::new()).unwrap();
        assert_eq!(hit[0].message_uuid, "boundary");
        let new = dir.path().join("new");
        fs::write(&new, parent_text("β")).unwrap();
        fs::rename(&new, &parent).unwrap();
        let changed = read();
        assert!(!Arc::ptr_eq(&first, &changed));
        assert_eq!(
            matches(&changed, "α", true, false, &HashSet::new()).unwrap(),
            Vec::<SessionSearchHit>::new()
        );
        assert_eq!(
            matches(&changed, "β", true, false, &HashSet::new())
                .unwrap()
                .len(),
            1
        );
        #[cfg(unix)]
        {
            let modified = fs::metadata(&parent).unwrap().modified().unwrap();
            // Let even a coarse kernel ctime tick before the in-place rewrite.
            std::thread::sleep(std::time::Duration::from_millis(12));
            fs::write(&parent, parent_text("γ")).unwrap();
            fs::File::options()
                .write(true)
                .open(&parent)
                .unwrap()
                .set_modified(modified)
                .unwrap();
            let edited = read();
            assert_eq!(
                matches(&edited, "γ", true, false, &HashSet::new())
                    .unwrap()
                    .len(),
                1
            );
        }
        fs::remove_file(&parent).unwrap();
        assert_eq!(read().rows.len(), 2);
        fs::remove_file(&leaf).unwrap();
        assert!(projection(
            "claude",
            leaf.to_str().unwrap(),
            "α",
            SessionSearchField::Content
        )
        .is_err());
    }
}
