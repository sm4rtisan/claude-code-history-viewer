//! Seekable *display* rows for Codex. Positions count messages after
//! joining tool results, not JSONL records. Plain logs stay on disk. For a
//! zstd stream, group just the referenced records into small, independently
//! readable blocks while decoding. Oversized streams can always be replayed.

use super::decode::{Decoder, Projection, Recipe, Sink, Source};
use super::{evidence, is_compressed_rollout, validate_session_path, visit_open_lines};
use crate::commands::session::index_cache::{BuildLocks, IndexCache};
use crate::commands::stats::session_files::{self, FileVersion};
use crate::models::tool_results::{append_content_block, ToolOwners};
use crate::models::{ClaudeMessage, MessagePage, TokenUsage};
use memmap2::Mmap;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::Seek;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

const CACHE_BYTES: usize = 32 * 1024 * 1024;
const BLOCK_TARGET: usize = 128 * 1024;
const PACK_LIMIT: usize = 16 * 1024 * 1024;

static READERS: BuildLocks = BuildLocks::new();
static INDEXES: LazyLock<Mutex<IndexCache<PathBuf, Arc<Index>>>> =
    LazyLock::new(|| Mutex::new(IndexCache::new(32, CACHE_BYTES)));

#[derive(Clone, Copy)]
struct Span {
    // Always retain the original uncompressed byte offset for a replay.
    start: usize,
    len: usize,
    packed: Option<(u32, u32)>,
}

#[derive(Default)]
struct Packed {
    first: usize,
    blocks: VecDeque<(Box<[u8]>, usize)>,
    bytes: usize,
}

impl Packed {
    /// Preserve the recent end, where page requests normally start.
    fn trim_to(&mut self, limit: usize) {
        while self.bytes > limit {
            let Some((evicted, _)) = self.blocks.pop_front() else {
                break;
            };
            self.bytes -= evicted.len();
            self.first += 1;
        }
    }

    fn locate(&self, span: Span) -> Option<(usize, usize)> {
        let (block, offset) = span.packed?;
        let index = (block as usize).checked_sub(self.first)?;
        (index < self.blocks.len()).then_some((index, offset as usize))
    }
}

struct Packer {
    compressor: zstd::bulk::Compressor<'static>,
    packed: Packed,
    pending: Vec<u8>,
    limit: usize,
}

impl Packer {
    fn new(limit: usize) -> Option<Self> {
        Some(Self {
            compressor: zstd::bulk::Compressor::new(-3).ok()?,
            packed: Packed::default(),
            pending: Vec::with_capacity(BLOCK_TARGET),
            limit,
        })
    }
    fn flush(&mut self) -> bool {
        if self.pending.is_empty() {
            return true;
        }
        let Ok(compressed) = self.compressor.compress(&self.pending) else {
            return false;
        };
        let blocks = &mut self.packed;
        blocks.bytes += compressed.len();
        blocks
            .blocks
            .push_back((compressed.into_boxed_slice(), self.pending.len()));
        self.pending.clear();
        blocks.trim_to(self.limit);
        true
    }

    fn store(&mut self, line: &[u8]) -> Option<(u32, u32)> {
        if line.len() > BLOCK_TARGET {
            return None;
        }
        if self.pending.len() + line.len() > BLOCK_TARGET && !self.flush() {
            return None;
        }
        let block = (self.packed.first + self.packed.blocks.len())
            .try_into()
            .ok()?;
        let start = self.pending.len().try_into().ok()?;
        self.pending.extend_from_slice(line);
        Some((block, start))
    }
}

struct Input {
    source: Span,
    recipe: Recipe,
}

#[derive(Default)]
struct Links {
    results: Vec<Input>,
    changes: Vec<(usize, Span)>,
}

struct Row {
    uuid: Box<str>,
    assistant: bool,
    primary: Input,
    usage: Option<Box<TokenUsage>>,
    links: Option<Box<Links>>,
}

impl Row {
    fn links(&mut self) -> &mut Links {
        self.links.get_or_insert_with(Default::default)
    }
}

struct Index {
    version: Option<FileVersion>,
    rows: Vec<Row>,
    packed: Option<Packed>,
    weight: usize,
}

struct Builder {
    rows: Vec<Row>,
    tools: ToolOwners,
    pending: Vec<(usize, Span)>,
    packer: Option<Packer>,
}

impl Builder {
    fn span(&mut self, src: Source<'_>) -> Span {
        Span {
            start: src.start,
            len: src.bytes.len(),
            packed: self.packer.as_mut().and_then(|p| p.store(src.bytes)),
        }
    }

    fn finish(mut self, version: Option<FileVersion>, budget: usize) -> Index {
        let mut packed = self
            .packer
            .and_then(|mut packer| packer.flush().then_some(packer.packed));
        self.rows.shrink_to_fit();
        let mut weight = self.rows.capacity() * size_of::<Row>();
        let mut previous = None;
        for row in &self.rows {
            weight += row.uuid.len() + row.primary.recipe.weight(previous);
            previous = Some(&row.primary.recipe);
            if let Some(usage) = &row.usage {
                weight += size_of::<TokenUsage>()
                    + usage.service_tier.as_ref().map_or(0, String::capacity);
            }
            if let Some(links) = &row.links {
                weight += size_of::<Links>()
                    + links.results.capacity() * size_of::<Input>()
                    + links.changes.capacity() * size_of::<(usize, Span)>();
                for result in &links.results {
                    weight += result.recipe.weight(previous);
                    previous = Some(&result.recipe);
                }
            }
        }
        if let Some(blocks) = &mut packed {
            // When the rows are large, shed optional bodies first. Dropping
            // the entire index would reparse the file for every offset.
            let overhead = blocks.blocks.capacity() * size_of::<(Box<[u8]>, usize)>();
            if weight < budget {
                blocks.trim_to(budget.saturating_sub(weight + overhead));
                blocks.blocks.shrink_to_fit();
            }
            weight += blocks.bytes + blocks.blocks.capacity() * size_of::<(Box<[u8]>, usize)>();
        }
        Index {
            version,
            rows: self.rows,
            packed,
            weight,
        }
    }
}

impl Sink for Builder {
    const PROJECTION: Projection = Projection::Index;
    fn push(&mut self, src: Source<'_>, recipe: Recipe, mut message: ClaudeMessage) {
        let input = Input {
            source: self.span(src),
            recipe,
        };
        let assistant = message.message_type == "assistant";
        // Each Codex output record projects to exactly one result block.
        let mut target = None;
        if self
            .tools
            .move_results(&mut message, |i, _| target = Some(i))
        {
            if let Some(i) = target {
                self.rows[i].links().results.push(input);
                return;
            }
        }
        self.tools.remember(&message, self.rows.len());
        let mut row = Row {
            uuid: message.uuid.into_boxed_str(),
            assistant,
            primary: input,
            usage: None,
            links: None,
        };
        if !self.pending.is_empty() {
            row.links().changes = std::mem::take(&mut self.pending);
        }
        self.rows.push(row);
    }

    fn usage(&mut self, usage: TokenUsage) {
        if let Some(row) = self.rows.last_mut() {
            if row.assistant && row.usage.is_none() {
                row.usage = Some(Box::new(usage));
            }
        }
    }

    fn file_change(&mut self, src: Source<'_>, _: Value) {
        let change = (src.slot, self.span(src));
        if let Some(row) = self.rows.last_mut() {
            row.links().changes.push(change);
        } else {
            self.pending.push(change);
        }
    }
}

fn build(
    path: &Path,
    file: &File,
    version: Option<FileVersion>,
    limit: usize,
) -> Result<Index, String> {
    #[cfg(test)]
    super::FULL_READS.lock().unwrap().push(path.to_owned());
    let mut decoder = Decoder::new(path);
    let mut out = Builder {
        rows: Vec::new(),
        tools: ToolOwners::default(),
        pending: Vec::new(),
        packer: is_compressed_rollout(path)
            .then(|| Packer::new(limit))
            .flatten(),
    };
    let mut start = 0;
    let mut slot = 0;
    visit_open_lines(path, file, version.map(|v| v.len), |bytes| {
        if !bytes.is_empty() {
            decoder.accept(Source { slot, start, bytes }, &mut out);
            slot += 1;
        }
        start += bytes.len() + 1;
        true
    })?;
    Ok(out.finish(version, CACHE_BYTES.saturating_sub(path.as_os_str().len())))
}

fn cached(path: &Path, version: Option<FileVersion>) -> Option<Arc<Index>> {
    let version = version?;
    let mut indexes = INDEXES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    indexes
        .get(path)
        .filter(|index| index.version == Some(version))
        .cloned()
}

struct Window {
    source: session_files::HistorySnapshot,
    index: Arc<Index>,
}

impl Window {
    fn open(path: PathBuf, verify_growth: bool) -> Result<Self, String> {
        let _building = READERS.acquire(&path);
        // Validate and open the current regular file even on a cache hit.
        let source = session_files::HistorySnapshot::open(path, verify_growth)?;
        let path = &source.path;
        let version = source.version;
        if let Some(index) = cached(path, version) {
            return Ok(Self { source, index });
        }
        let index = Arc::new(build(path, &source.file, version, PACK_LIMIT)?);
        if version.is_some() && source.unchanged() {
            let cost = index.weight + path.as_os_str().len();
            INDEXES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .put(path.clone(), index.clone(), cost);
        }
        Ok(Self { source, index })
    }

    fn page(&mut self, offset: usize, limit: usize) -> Result<MessagePage, String> {
        let rows = &self.index.rows;
        let total_count = rows.len();
        let end = total_count.saturating_sub(offset);
        let start = end.saturating_sub(limit);
        let page = &rows[start..end];
        let mut messages = Vec::with_capacity(page.len());
        if !page.is_empty() {
            let mut reader = Reader::for_rows(&mut self.source, self.index.packed.as_ref(), page)?;
            for row in page {
                messages.push(reader.row(row)?);
            }
        }
        Ok(MessagePage {
            messages,
            total_count,
            has_more: start > 0,
            next_offset: offset + page.len(),
            revision: None,
        })
    }
}

/// The mapping and decompression buffer belong to a single request. Never
/// keep file handles open or return borrowed bytes from the shared index.
struct Reader<'a> {
    plain: Option<Mmap>,
    packed: Option<&'a Packed>,
    block: Option<usize>,
    decoded: Vec<u8>,
    spilled: HashMap<usize, Vec<u8>>,
    scratch: Vec<u8>,
}

impl<'a> Reader<'a> {
    #[allow(unsafe_code)]
    fn for_rows(
        source: &mut session_files::HistorySnapshot,
        packed: Option<&'a Packed>,
        rows: &[Row],
    ) -> Result<Self, String> {
        let limit = source.limit();
        let path = &source.path;
        let file = &mut source.file;
        let mut spilled = HashMap::new();
        let plain = if is_compressed_rollout(path) {
            // A very large line or a block outside the byte budget can
            // be served from the source without reconstructing other rows.
            let mut need = HashSet::new();
            let mut collect = |span: Span| {
                if packed.and_then(|p| p.locate(span)).is_none() {
                    need.insert(span.start);
                }
            };
            for row in rows {
                collect(row.primary.source);
                if let Some(links) = &row.links {
                    for result in &links.results {
                        collect(result.source);
                    }
                    for (_, span) in &links.changes {
                        collect(*span);
                    }
                }
            }
            if !need.is_empty() {
                file.rewind().map_err(|e| e.to_string())?;
                let mut start = 0;
                visit_open_lines(path, file, limit, |bytes| {
                    if need.remove(&start) {
                        spilled.insert(start, bytes.to_vec());
                    }
                    start += bytes.len() + 1;
                    !need.is_empty()
                })?;
                if !need.is_empty() {
                    return Err(missing_record());
                }
            }
            None
        } else {
            // SAFETY: short-lived read-only view of the validated rollout.
            Some(unsafe { Mmap::map(&*file) }.map_err(|e| e.to_string())?)
        };
        Ok(Self {
            plain,
            packed,
            spilled,
            block: None,
            decoded: Vec::new(),
            scratch: Vec::new(),
        })
    }

    fn value(&mut self, span: Span) -> Result<Value, String> {
        let bytes = if let Some(plain) = &self.plain {
            plain.get(span.start..span.start + span.len)
        } else if let Some((packed, (i, start))) =
            self.packed.and_then(|p| Some((p, p.locate(span)?)))
        {
            if self.block != Some(i) {
                let (block, size) = &packed.blocks[i];
                self.decoded = zstd::bulk::decompress(block, *size).map_err(|e| e.to_string())?;
                self.block = Some(i);
            }
            self.decoded.get(start..start + span.len)
        } else {
            self.spilled
                .get(&span.start)
                .map(Vec::as_slice)
                .filter(|b| b.len() == span.len)
        }
        .ok_or_else(missing_record)?;
        self.scratch.clear();
        self.scratch.extend_from_slice(bytes);
        simd_json::from_slice(&mut self.scratch).map_err(|_| missing_record())
    }

    fn render(&mut self, input: &Input) -> Result<ClaudeMessage, String> {
        let value = self.value(input.source)?;
        input.recipe.replay(&value).ok_or_else(missing_record)
    }

    fn row(&mut self, row: &Row) -> Result<ClaudeMessage, String> {
        let mut message = self.render(&row.primary)?;
        if message.uuid != row.uuid.as_ref() {
            return Err(missing_record());
        }
        message.usage = row.usage.as_deref().cloned();
        if let Some(links) = &row.links {
            for result in &links.results {
                let mut output = self.render(result)?;
                let block = output
                    .content
                    .as_mut()
                    .and_then(Value::as_array_mut)
                    .and_then(Vec::pop)
                    .filter(|block| {
                        block.get("type").and_then(Value::as_str) == Some("tool_result")
                    })
                    .ok_or_else(missing_record)?;
                append_content_block(&mut message, block);
            }
            for (slot, span) in &links.changes {
                let change = self.value(*span)?;
                evidence::file_change(
                    &mut message,
                    serde_json::json!({"sourceLine":slot,"record":change}),
                );
            }
        }
        Ok(message)
    }
}

fn missing_record() -> String {
    "Codex rollout changed while reading a message".to_string()
}

// Each provider resolves the path under its own roots on every attempt,
// including a retry after the writer has rotated the file.
fn with_window<T>(
    resolve: impl Fn() -> Result<PathBuf, String>,
    read: impl Fn(&mut Window) -> Result<T, String>,
) -> Result<T, String> {
    for attempt in 0..2 {
        let mut window = Window::open(resolve()?, attempt > 0)?;
        let result = read(&mut window);
        if window.source.readable() {
            return result;
        }
    }
    Err(missing_record())
}

// Codex rollouts have no Claude sidechain rows. Offsets count the merged rows.
pub(crate) fn page(path: &str, offset: usize, limit: usize) -> Result<MessagePage, String> {
    let page = rollout_page(
        || validate_session_path(Path::new(path), path),
        offset,
        limit,
    )?;
    crate::commands::watcher::recent::viewed(path);
    Ok(page)
}

pub(crate) fn offset(path: &str, uuid: &str) -> Result<Option<usize>, String> {
    rollout_offset(|| validate_session_path(Path::new(path), path), uuid)
}

pub(in crate::providers) fn rollout_page(
    resolve: impl Fn() -> Result<PathBuf, String>,
    offset: usize,
    limit: usize,
) -> Result<MessagePage, String> {
    with_window(resolve, |window| window.page(offset, limit))
}

pub(in crate::providers) fn rollout_offset(
    resolve: impl Fn() -> Result<PathBuf, String>,
    uuid: &str,
) -> Result<Option<usize>, String> {
    with_window(resolve, |window| {
        Ok(window
            .index
            .rows
            .iter()
            .rev()
            .position(|r| &*r.uuid == uuid))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::codex::parse_rollout_file;
    use serde_json::json;
    use std::fs;
    use tempfile::TempDir;

    fn text(n: usize) -> Value {
        json!({"type":"response_item","payload":{"type":"message","role":"assistant",
            "content":[{"type":"output_text","text":"일".repeat(n)}]}})
    }

    fn mixed_rollout() -> String {
        let mut items = vec![
            json!({"type":"session_meta","payload":{"id":"session"}}),
            json!({"type":"session_meta","payload":{"id":"parent"}}),
            json!({"type":"event_msg","payload":{"type":"patch_apply_begin","call_id":"first"}}),
            json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"t"}}),
            json!({"type":"turn_context","payload":{"model":"old","turn_id":"t","cwd":"/work"}}),
            json!({"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{}","call_id":"x"}}),
            json!({"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":8,"output_tokens":3}}}}),
            json!({"type":"response_item","payload":{"type":"unrecognized"}}),
            json!({"type":"event_msg","payload":{"type":"user_message","message":"duplicate"}}),
        ];
        // The first result belongs to a tool outside the most recent 200 rows.
        items.extend((1..=203).map(text));
        items.extend([
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"x","output":"first result"}}),
            json!({"type":"event_msg","payload":{"type":"patch_apply_end","call_id":"first"}}),
            json!({"type":"event_msg","payload":{"type":"token_count","serviceTier":"fast","info":{"total_token_usage":{"input_tokens":20,"output_tokens":8,"cached_input_tokens":2}}}}),
            json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"t"}}),
            json!({"type":"turn_context","payload":{"model":"new","turn_id":"t2"}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","input":"patch","call_id":"x"}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"x","output":"second result"}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"x","output":"third result"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"orphan","output":"standalone"}}),
            json!({"type":"compacted","payload":{"message":"summary"}}),
            text(BLOCK_TARGET),
            text(2),
        ]);
        items
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\r\n\n{malformed}\n")
    }

    #[test]
    fn random_pages_equal_full_rows_even_after_packed_blocks_are_evicted() {
        let dir = TempDir::new().unwrap();
        let plain = mixed_rollout();
        let packed = zstd::stream::encode_all(plain.as_bytes(), 1).unwrap();
        for (suffix, bytes, limit) in [
            ("jsonl", plain.as_bytes(), 0),
            ("jsonl.zst", packed.as_slice(), PACK_LIMIT),
            ("jsonl.zst", packed.as_slice(), 0),
        ] {
            let path = dir.path().join(format!("rollout-test.{suffix}"));
            fs::write(&path, bytes).unwrap();
            let expected = parse_rollout_file(&path).unwrap();
            assert!(expected.len() > 205);
            assert_eq!(expected[0].message_type, "progress");
            assert!(expected[1]
                .content
                .as_ref()
                .unwrap()
                .to_string()
                .contains("first result"));
            assert_eq!(expected[204].usage.as_ref().unwrap().input_tokens, Some(10));
            let source = session_files::HistorySnapshot::open(path, false).unwrap();
            let index = build(&source.path, &source.file, source.version, limit).unwrap();
            if let Some(packed) = &index.packed {
                assert!(packed.bytes <= limit);
                assert_eq!(packed.blocks.is_empty(), limit == 0);
                assert!(index.rows[index.rows.len() - 2]
                    .primary
                    .source
                    .packed
                    .is_none());
            }
            let mut window = Window {
                source,
                index: Arc::new(index),
            };
            for (offset, size) in [(0, 200), (200, 200), (4, 1), (usize::MAX, 100), (5, 4)] {
                let page = window.page(offset, size).unwrap();
                let end = expected.len().saturating_sub(offset);
                let start = end.saturating_sub(size);
                assert_eq!(page.total_count, expected.len());
                assert_eq!(page.has_more, start > 0);
                assert_eq!(page.next_offset, offset + (end - start));
                assert_eq!(
                    serde_json::to_value(page.messages).unwrap(),
                    serde_json::to_value(&expected[start..end]).unwrap()
                );
            }
        }
    }
}
