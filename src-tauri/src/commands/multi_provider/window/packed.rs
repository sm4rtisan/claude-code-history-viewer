//! Compact storage for merged transcripts that exceed the plain row budget.
//! Short independent blocks keep decoding local to the requested page.
use crate::commands::session::find::{append_search_text, hidden_system_type};
use crate::commands::session::{SessionSearchField, SessionSearchHit};
use crate::models::{ClaudeMessage, MessagePage};
use memchr::memmem::Finder;
use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};

const CHUNK: usize = 128;
const MAX_BLOCK_BYTES: usize = 4 * 1024 * 1024;

struct Stored {
    data: Box<[u8]>,
    size: usize,
}

impl Stored {
    fn encode(compressor: &mut zstd::bulk::Compressor<'_>, raw: &[u8]) -> Option<Self> {
        if raw.len() > MAX_BLOCK_BYTES {
            return None;
        }
        Some(Self {
            data: compressor.compress(raw).ok()?.into_boxed_slice(),
            size: raw.len(),
        })
    }

    fn decode(&self) -> Option<Vec<u8>> {
        zstd::bulk::decompress(&self.data, self.size).ok()
    }
}

struct Row {
    uuid: Box<str>,
    content_len: u32,
    tools_len: u32,
    sidechain: bool,
    system: bool,
}

enum Messages {
    Compressed(Stored),
    // Avoid an oversize serialization buffer. Only this one row stays
    // plain, and only if its entire allocation fits the shared budget.
    Single(Box<ClaudeMessage>),
}

struct Block {
    rows: Box<[Row]>,
    main_count: usize,
    messages: Messages,
    text: Option<Stored>,
}

impl Block {
    fn count(&self, exclude: bool) -> usize {
        if exclude {
            self.main_count
        } else {
            self.rows.len()
        }
    }

    fn encode(
        input: &[ClaudeMessage],
        compressor: &mut zstd::bulk::Compressor<'_>,
        used: &AtomicUsize,
        budget: usize,
    ) -> Option<Self> {
        if used.load(Ordering::Relaxed) >= budget {
            return None;
        }
        let mut cost = size_of::<Self>()
            + size_of::<Row>() * input.len()
            + input.iter().map(|row| row.uuid.len()).sum::<usize>();
        let plain = input.len() == 1 && super::heap_bytes(&input[0]) > MAX_BLOCK_BYTES / 2;
        let encoded = if plain {
            cost += size_of::<ClaudeMessage>() + super::heap_bytes(&input[0]);
            None
        } else {
            let data = Stored::encode(compressor, &serde_json::to_vec(input).ok()?)?;
            cost += data.data.len();
            Some(data)
        };
        if used.fetch_add(cost, Ordering::Relaxed) + cost > budget {
            return None;
        }
        let messages = match encoded {
            Some(data) => Messages::Compressed(data),
            None => Messages::Single(Box::new(input[0].clone())),
        };
        let rows = input
            .iter()
            .map(|row| Row {
                uuid: row.uuid.as_str().into(),
                content_len: 0,
                tools_len: 0,
                sidechain: !super::main_row(row),
                system: hidden_system_type(&row.message_type),
            })
            .collect::<Box<[_]>>();
        Some(Self {
            main_count: rows.iter().filter(|r| !r.sidechain).count(),
            rows,
            messages,
            text: None,
        })
    }

    // The search projection is optional. If it doesn't fit, find() can
    // derive it from this block instead.
    fn index_text(
        &mut self,
        input: &[ClaudeMessage],
        compressor: &mut zstd::bulk::Compressor<'_>,
        used: &AtomicUsize,
        budget: usize,
    ) -> Option<()> {
        if matches!(self.messages, Messages::Single(_)) || used.load(Ordering::Relaxed) >= budget {
            return None;
        }
        let mut text = Vec::new();
        for (row, source) in self.rows.iter_mut().zip(input) {
            row.content_len = append_search_text(&mut text, source, SessionSearchField::Content)
                .try_into()
                .ok()?;
            row.tools_len = append_search_text(&mut text, source, SessionSearchField::ToolId)
                .try_into()
                .ok()?;
        }
        let text = Stored::encode(compressor, &text)?;
        let bytes = text.data.len();
        if used.fetch_add(bytes, Ordering::Relaxed) + bytes > budget {
            used.fetch_sub(bytes, Ordering::Relaxed);
            return None;
        }
        self.text = Some(text);
        Some(())
    }

    fn decode(&self) -> Option<Cow<'_, [ClaudeMessage]>> {
        let raw = match &self.messages {
            Messages::Compressed(data) => data.decode()?,
            Messages::Single(row) => {
                return Some(Cow::Borrowed(std::slice::from_ref(row.as_ref())))
            }
        };
        let rows: Vec<ClaudeMessage> = serde_json::from_slice(&raw).ok()?;
        // Optional nulls and numbers must survive the model round trip
        // byte for byte. If they cannot, fall back to the provider.
        (serde_json::to_vec(&rows).ok()? == raw).then_some(Cow::Owned(rows))
    }
}

pub(crate) struct Packed(Box<[Block]>);

impl Packed {
    pub(super) fn build(rows: &[ClaudeMessage], budget: usize) -> Option<(Self, usize)> {
        if rows.len().saturating_mul(size_of::<Row>()) > budget {
            return None;
        }
        // Leave room for JSON keys, split wide rows into shorter blocks,
        // and isolate individual values that should stay uncompressed.
        let mut chunks = Vec::with_capacity(rows.len().div_ceil(CHUNK));
        let mut start = 0;
        let mut bytes = 0;
        for (i, row) in rows.iter().enumerate() {
            let cost = super::heap_bytes(row);
            if cost > budget {
                return None;
            }
            if i > start && (i - start == CHUNK || bytes + cost > MAX_BLOCK_BYTES / 2) {
                chunks.push(&rows[start..i]);
                start = i;
                bytes = 0;
            }
            bytes += cost;
        }
        if start < rows.len() {
            chunks.push(&rows[start..]);
        }
        let used = AtomicUsize::new(0);
        let index_bytes = AtomicUsize::new(0);
        // Encode both views together while the source block is hot. Limit
        // provisional text to the remaining space at the time of encoding.
        let mut blocks = chunks
            .into_par_iter()
            .map_init(
                || zstd::bulk::Compressor::new(1).ok(),
                |codec, chunk| {
                    let codec = codec.as_mut()?;
                    let mut block = Block::encode(chunk, codec, &used, budget)?;
                    let left = budget.saturating_sub(used.load(Ordering::Relaxed));
                    let _ = block.index_text(chunk, codec, &index_bytes, left);
                    Some(block)
                },
            )
            .collect::<Option<Vec<_>>>()?;
        // Later pages have priority over any earlier text reservations.
        let mut bytes = used.into_inner();
        for block in &mut blocks {
            if let Some(text) = &block.text {
                if text.data.len() <= budget - bytes {
                    bytes += text.data.len();
                } else {
                    block.text = None;
                }
            }
        }
        Some((Self(blocks.into_boxed_slice()), bytes))
    }

    pub(in crate::commands) fn offset(&self, uuid: &str, exclude: bool) -> Option<usize> {
        self.0
            .iter()
            .rev()
            .flat_map(|block| block.rows.iter().rev())
            .filter(|row| !exclude || !row.sidechain)
            .position(|row| row.uuid.as_ref() == uuid)
    }

    pub(in crate::commands) fn page(
        &self,
        offset: usize,
        limit: usize,
        exclude: bool,
    ) -> Option<MessagePage> {
        let total_count: usize = self.0.iter().map(|b| b.count(exclude)).sum();
        let end = total_count.saturating_sub(offset);
        let start = end.saturating_sub(limit);
        let mut messages = Vec::with_capacity(end - start);
        let mut pos = 0;
        for block in &self.0 {
            if pos >= end {
                break;
            }
            let next = pos + block.count(exclude);
            if next > start {
                messages.extend(
                    block
                        .decode()?
                        .into_owned()
                        .into_iter()
                        .filter(|msg| !exclude || super::main_row(msg))
                        .skip(start.saturating_sub(pos))
                        .take(end - pos.max(start)),
                );
            }
            pos = next;
        }
        Some(MessagePage {
            revision: None,
            total_count,
            messages,
            has_more: start > 0,
            next_offset: offset + (end - start),
        })
    }

    pub(in crate::commands) fn find(
        &self,
        query: &str,
        field: SessionSearchField,
        exclude: bool,
        show_system: bool,
        hidden: &HashSet<String>,
    ) -> Option<Vec<SessionSearchHit>> {
        let finder = Finder::new(query.as_bytes());
        let parts = self
            .0
            .par_iter()
            .map(|block| {
                let (text, messages) = match &block.text {
                    Some(stored) => (Some(stored.decode()?), Cow::Borrowed(&[][..])),
                    None => (None, block.decode()?),
                };
                let mut scratch = Vec::new();
                let mut visible = 0;
                let mut start = 0;
                let mut hits = Vec::new();
                for (index, row) in block.rows.iter().enumerate() {
                    let middle = start + row.content_len as usize;
                    let end = middle + row.tools_len as usize;
                    let range = match field {
                        SessionSearchField::Content => start..middle,
                        SessionSearchField::ToolId => middle..end,
                    };
                    start = end;
                    if (exclude && row.sidechain)
                        || (!show_system && row.system)
                        || hidden.contains(row.uuid.as_ref())
                    {
                        continue;
                    }
                    let bytes = if let Some(data) = &text {
                        data.get(range)?
                    } else {
                        scratch.clear();
                        append_search_text(&mut scratch, messages.get(index)?, field);
                        &scratch
                    };
                    let count = finder.find_iter(bytes).count();
                    if count > 0 {
                        hits.push(SessionSearchHit {
                            message_uuid: row.uuid.to_string(),
                            message_index: visible,
                            match_count: count,
                        });
                    }
                    visible += 1;
                }
                Some((visible, hits))
            })
            .collect::<Option<Vec<_>>>()?;
        let mut base = 0;
        let mut out = Vec::new();
        for (visible, hits) in parts {
            out.extend(hits.into_iter().map(|mut hit| {
                hit.message_index += base;
                hit
            }));
            base += visible;
        }
        out.reverse();
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::multi_provider::{merge_tool_execution_messages, window};
    use crate::commands::session::find::find_in_messages;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn wide_rows_split_early_without_raising_the_decompression_limit() {
        let mut rows: Vec<_> = (0..CHUNK)
            .map(|i| ClaudeMessage {
                uuid: format!("wide-{i}"),
                message_type: "user".into(),
                content: Some(json!("word ".repeat(8000))),
                ..Default::default()
            })
            .collect();
        let (packed, cost) = Packed::build(&rows, 1024 * 1024).unwrap();
        assert!(cost <= 1024 * 1024);
        assert!(packed.0.len() > 1);
        let page = packed.page(2, CHUNK, false).unwrap();
        assert_eq!(page.messages.len(), CHUNK - 2);
        assert_eq!(page.messages[70].content, rows[70].content);
        rows[0].content = Some(json!("x".repeat(MAX_BLOCK_BYTES + 1)));
        assert!(Packed::build(&rows, 1024 * 1024).is_none());
    }

    #[test]
    fn a_single_large_value_is_charged_in_full_and_searchable() {
        let rows = Arc::new(vec![
            ClaudeMessage {
                uuid: "head".into(),
                content: Some(json!("match")),
                ..Default::default()
            },
            ClaudeMessage {
                uuid: "large".into(),
                content: Some(json!(format!(
                    "match {} Match",
                    "x".repeat(MAX_BLOCK_BYTES + 128)
                ))),
                ..Default::default()
            },
            ClaudeMessage {
                uuid: "last".into(),
                content: Some(json!("match")),
                ..Default::default()
            },
        ]);
        assert!(Packed::build(&rows, MAX_BLOCK_BYTES).is_none());
        let (packed, cost) = Packed::build(&rows, 2 * MAX_BLOCK_BYTES).unwrap();
        assert!((MAX_BLOCK_BYTES..=2 * MAX_BLOCK_BYTES).contains(&cost));
        assert_eq!(packed.offset("large", false), Some(1));
        let page = packed.page(1, 1, false).unwrap();
        assert_eq!(page.messages[0].content, rows[1].content);
        let field = SessionSearchField::Content;
        let hidden = HashSet::new();
        let expected = find_in_messages(&rows, None, "match", field, false, true, &hidden);
        assert_eq!(expected[1].match_count, 2);
        assert_eq!(
            packed.find("match", field, false, true, &hidden),
            Some(expected)
        );
    }

    #[test]
    fn compressed_windows_and_hits_follow_merged_rows_across_blocks() {
        let mut rows: Vec<_> = (0..397)
            .map(|i| ClaudeMessage {
                uuid: format!("id-{}", i % 308),
                is_sidechain: Some(i % 5 == 2),
                message_type: if i % 19 == 0 { "progress" } else { "user" }.into(),
                content: Some(json!([{"type":"text","text":format!("{i} 한국어 ABC abc")}])),
                ..Default::default()
            })
            .collect();
        rows[10].message_type = "assistant".into();
        rows[10].content =
            Some(json!([{"type":"tool_use","name":"read","id":"call1","input":{"name":"abc"}}]));
        rows[300].content =
            Some(json!([{"type":"tool_result","tool_use_id":"call1","content":"result abc"}]));
        let rows = Arc::new(merge_tool_execution_messages(rows));
        assert_eq!(rows.len(), 396);
        assert!(Packed::build(&rows, 1).is_none());
        let (packed, cost) = Packed::build(&rows, 1024 * 1024).unwrap();
        assert!(cost < 1024 * 1024);
        // The last bytes of the budget are optional search material.
        // Even without it, pages, offsets, filtering and hits must agree.
        let (lean, lean_cost) = Packed::build(&rows, cost - 1).unwrap();
        assert!(lean_cost < cost);
        for packed in [packed, lean] {
            let hidden = HashSet::from(["id-45".to_owned(), "id-206".to_owned()]);
            for exclude in [true, false] {
                for start in [0, 97, 123, 300, 395, 400, usize::MAX] {
                    let expected = window::page(Arc::clone(&rows), start, 140, exclude);
                    let actual = packed.page(start, 140, exclude).unwrap();
                    assert_eq!(
                        serde_json::to_value(expected).unwrap(),
                        serde_json::to_value(actual).unwrap()
                    );
                }
                for id in ["id-0", "id-301", "id-105", "id-2", "missing"] {
                    assert_eq!(
                        packed.offset(id, exclude),
                        window::offset(&rows, id, exclude)
                    );
                }
                for (needle, field) in [
                    ("abc", SessionSearchField::Content),
                    ("call1", SessionSearchField::ToolId),
                    ("result", SessionSearchField::Content),
                ] {
                    for system in [true, false] {
                        let expected =
                            find_in_messages(&rows, None, needle, field, exclude, system, &hidden);
                        assert_eq!(
                            Some(expected),
                            packed.find(needle, field, exclude, system, &hidden)
                        );
                    }
                }
            }
        }
    }
}
