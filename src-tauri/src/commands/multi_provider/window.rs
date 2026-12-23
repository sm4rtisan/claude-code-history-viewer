//! Shared view of providers that return a whole, normalized transcript.
//! Keep the merged rows once. Different display filters and search queries
//! must neither duplicate the transcript nor change its pagination.

mod packed;
use packed::Packed;

use super::{load_non_claude_messages, merge_tool_execution_messages};
use crate::commands::session::index_cache::{json_heap_bytes, BuildLocks, IndexCache};
use crate::commands::session::{
    conversation_branches_from_messages, ContentIndex, ConversationBranches,
};
use crate::models::{ClaudeMessage, MessagePage};
use crate::providers::message_source::Version;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};

const BUDGET: usize = 64 * 1024 * 1024;
const TEXT_LIMIT: usize = 16 * 1024 * 1024;
type Rows = Arc<Vec<ClaudeMessage>>;
type Branches = Option<Arc<ConversationBranches>>;

fn branch_bytes(branches: &Branches) -> usize {
    let Some(b) = branches else {
        return 0;
    };
    use crate::commands::session::{BranchOption, BranchPoint};
    size_of::<ConversationBranches>()
        + b.points.capacity() * size_of::<BranchPoint>()
        + b.options.capacity() * size_of::<BranchOption>()
        + b.membership.capacity() * 2 * size_of::<(String, u32)>()
        + b.membership.keys().map(String::capacity).sum::<usize>()
        + b.points
            .iter()
            .map(|p| p.parent_uuid.capacity() + p.option_ids.capacity() * size_of::<u32>())
            .sum::<usize>()
        + b.options
            .iter()
            .map(|o| o.head_uuid.capacity() + o.anchor_uuid.capacity())
            .sum::<usize>()
}

#[derive(Clone)]
pub(crate) struct Transcript {
    pub messages: Rows,
    pub index: Option<Arc<ContentIndex>>,
    pub(super) branches: Branches,
}

#[derive(Clone)]
enum Cached {
    Plain(Transcript),
    Packed(Arc<Packed>, Branches),
    // The worker owns the transient input, never the LRU.
    Packing(Weak<Vec<ClaudeMessage>>, Branches),
    // Do not retry expensive compression on every scroll or keystroke.
    TooLarge,
}

type Key = (String, String);
type Cache = IndexCache<Key, (Arc<Version>, Cached)>;
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(Cache::new(8, BUDGET)));
static READERS: BuildLocks = BuildLocks::new();

/// Drop any derived copies when the user unregisters an export.
pub(crate) fn evict(provider: &str, remove: impl Fn(&str) -> bool) {
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let stale: Vec<_> = cache
        .iter()
        .filter(|((p, session), _)| p == provider && remove(session))
        .map(|(key, _)| key.clone())
        .collect();
    for key in stale {
        cache.remove(&key);
    }
}

/// Charge the original allocation, including spare rows and nested JSON
/// (tool output and base64 content in particular), not the on-disk file size.
fn heap_bytes(row: &ClaudeMessage) -> usize {
    let strings = [
        Some(&row.uuid),
        Some(&row.session_id),
        Some(&row.timestamp),
        Some(&row.message_type),
        row.parent_uuid.as_ref(),
        row.project_name.as_ref(),
        row.project_path.as_ref(),
        row.role.as_ref(),
        row.model.as_ref(),
        row.stop_reason.as_ref(),
        row.message_id.as_ref(),
        row.tool_use_id.as_ref(),
        row.parent_tool_use_id.as_ref(),
        row.operation.as_ref(),
        row.subtype.as_ref(),
        row.level.as_ref(),
        row.stop_reason_system.as_ref(),
        row.provider.as_ref(),
        row.usage.as_ref().and_then(|u| u.service_tier.as_ref()),
    ];
    let values = [
        &row.content,
        &row.tool_use,
        &row.tool_use_result,
        &row.data,
        &row.snapshot,
        &row.hook_infos,
        &row.compact_metadata,
        &row.microcompact_metadata,
        &row.source_execution,
        &row.codex_evidence,
    ];
    strings
        .into_iter()
        .flatten()
        .map(String::capacity)
        .sum::<usize>()
        + values
            .into_iter()
            .flatten()
            .map(json_heap_bytes)
            .sum::<usize>()
}

fn charge(rows: &Vec<ClaudeMessage>, overhead: usize, budget: usize) -> Option<usize> {
    let mut size = rows.capacity() * size_of::<ClaudeMessage>() + overhead;
    if size > budget {
        return None;
    }
    for row in rows {
        size += heap_bytes(row);
        if size > budget {
            return None;
        }
    }
    Some(size)
}

// A large session can be read again while its compact blocks are being
// built. Limit that transient work to one input and never queue full logs.
const MAX_PACK_INPUT: usize = 4 * BUDGET;
static PACKING: AtomicBool = AtomicBool::new(false);

struct Packing;
impl Drop for Packing {
    fn drop(&mut self) {
        PACKING.store(false, Ordering::Release);
    }
}

fn start_packing(key: Key, version: Arc<Version>, rows: &Transcript, overhead: usize) {
    if PACKING.swap(true, Ordering::AcqRel) {
        return;
    }
    let permit = Packing;
    let weak = Arc::downgrade(&rows.messages);
    CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .put(
            key.clone(),
            (
                version,
                Cached::Packing(weak.clone(), rows.branches.clone()),
            ),
            overhead,
        );
    let input = Arc::clone(&rows.messages);
    // No additional I/O: the input is the validated, already merged view.
    // Each lookup still resolves the source and checks its current version.
    tauri::async_runtime::spawn_blocking(move || {
        let _permit = permit;
        let built = Packed::build(&input, BUDGET - overhead);
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        finish_packing(&mut cache, key, &weak, built, overhead);
        // Publish first. Dropping a large Vec can take many milliseconds,
        // during which a pending weak reference would already be dead.
        drop(cache);
        drop(input);
    });
}

fn finish_packing(
    cache: &mut Cache,
    key: Key,
    pending: &Weak<Vec<ClaudeMessage>>,
    built: Option<(Packed, usize)>,
    overhead: usize,
) {
    // A write, eviction, or unregistration during the build wins.
    if !matches!(cache.get(&key), Some((_, Cached::Packing(active, _))) if active.ptr_eq(pending)) {
        return;
    }
    if let Some((version, Cached::Packing(_, branches))) = cache.remove(&key) {
        let (entry, size) = match built {
            Some((packed, bytes)) => (Cached::Packed(Arc::new(packed), branches), bytes),
            None => (Cached::TooLarge, 0),
        };
        cache.put(key, (version, entry), overhead + size);
    }
}

/// Never use a path alone as evidence of freshness. If the provider can't
/// verify its sources, read through its normal loader for this request only.
pub(in crate::commands) fn read<T>(
    provider: &str,
    path: &str,
    complete_at: usize,
    plain: impl FnOnce(Transcript) -> T,
    packed: impl FnOnce(&Packed, &Branches) -> Option<T>,
) -> Result<T, String> {
    let reader = READERS.acquire(Path::new(path));
    let key = (provider.to_owned(), path.to_owned());
    let prior = {
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.get(&key).and_then(|(old, cached)| {
            // Take a strong reference before the worker can publish.
            let copied = match cached {
                Cached::Packing(weak, branches) => Cached::Plain(Transcript {
                    messages: weak.upgrade()?,
                    index: None,
                    branches: branches.clone(),
                }),
                other => other.clone(),
            };
            Some((Arc::clone(old), copied))
        })
    };
    let hit = prior.and_then(|(old, cached)| {
        if old.is_current(provider, path) {
            if complete_at > 0 {
                crate::commands::watcher::recent::viewed_source(path, &old);
            }
            return Some(cached);
        }
        // Release stale data before allocating the next version.
        CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&key);
        None
    });
    let mut bypass = false;
    match hit {
        Some(Cached::Plain(rows)) => {
            drop(reader);
            return Ok(plain(rows));
        }
        Some(Cached::Packed(cache, branches)) => {
            if let Some(value) = packed(&cache, &branches) {
                return Ok(value);
            }
            // Avoid retrying a failed model round trip on the same source.
            let mut cache = CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((prior, _)) = cache.remove(&key) {
                let cost = prior.bytes() + provider.len() + path.len();
                cache.put(key.clone(), (prior, Cached::TooLarge), cost);
            }
            bypass = true;
        }
        Some(Cached::TooLarge) => bypass = true,
        Some(Cached::Packing(..)) | None => {}
    }

    let version = if bypass {
        None
    } else {
        Version::resolve(provider, path).map(Arc::new)
    };
    let (raw, reusable) = match provider {
        "vibe" => crate::providers::vibe::load_for_window(path)?,
        "antigravity" => crate::providers::antigravity::load_for_window(path)?,
        _ if version.as_ref().is_some_and(|v| v.has_tree()) => {
            match version.as_ref().and_then(|v| v.read_tree(provider, path)) {
                Some(rows) => (rows, true),
                None => (load_non_claude_messages(provider, path)?, false),
            }
        }
        _ => (load_non_claude_messages(provider, path)?, true),
    };
    // Pi and its fork request the tree alongside the first page. Compute
    // from the unmerged nodes: a folded tool result can itself be a parent.
    let branches = matches!(provider, "pi" | "ompi")
        .then(|| Arc::new(conversation_branches_from_messages(&raw)));
    let mut rows = Transcript {
        messages: Arc::new(merge_tool_execution_messages(raw)),
        index: None,
        branches,
    };
    // Only page requests set a nonzero limit. Searches and offset lookups
    // do not extend the time a desktop session is monitored.
    if complete_at > 0 {
        if let Some(source) = version.as_ref() {
            crate::commands::watcher::recent::viewed_source(path, source);
        }
    }
    // The UI already owns a complete, single-page conversation.
    if let Some(version) = version
        .filter(|_| reusable && (rows.branches.is_some() || rows.messages.len() > complete_at))
    {
        let overhead = version.bytes() + provider.len() + path.len() + branch_bytes(&rows.branches);
        if overhead < BUDGET && version.is_current(provider, path) {
            let entry = match charge(&rows.messages, overhead, MAX_PACK_INPUT) {
                Some(cost) if cost <= BUDGET => {
                    let reservation = TEXT_LIMIT.min(cost / 2).min(BUDGET - cost);
                    rows.index = Some(Arc::new(ContentIndex::new(reservation)));
                    Some((Cached::Plain(rows.clone()), cost + reservation))
                }
                Some(_) => None,
                None => Some((Cached::TooLarge, overhead)),
            };
            if let Some((entry, cost)) = entry {
                CACHE
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .put(key, (version, entry), cost);
            } else {
                start_packing(key, version, &rows, overhead);
            }
        }
    }
    drop(reader);
    Ok(plain(rows))
}

#[cfg(test)]
pub(crate) fn messages(
    provider: &str,
    path: &str,
    complete_at: usize,
) -> Result<Transcript, String> {
    read(
        provider,
        path,
        complete_at,
        std::convert::identity,
        |_, _| None,
    )
}

fn main_row(msg: &ClaudeMessage) -> bool {
    !msg.is_sidechain.unwrap_or(false)
}

pub(super) fn offset(rows: &[ClaudeMessage], uuid: &str, exclude: bool) -> Option<usize> {
    rows.iter()
        .rev()
        .filter(|m| !exclude || main_row(m))
        .position(|m| m.uuid == uuid)
}

pub(super) fn page(rows: Rows, offset: usize, limit: usize, exclude: bool) -> MessagePage {
    let total_count = if exclude {
        rows.iter().filter(|m| main_row(m)).count()
    } else {
        rows.len()
    };
    let end = total_count.saturating_sub(offset);
    let start = end.saturating_sub(limit);
    let messages = match Arc::try_unwrap(rows) {
        Ok(mut owned) => {
            if total_count != owned.len() {
                owned.retain(main_row);
            }
            owned.drain(start..end).collect()
        }
        Err(shared) if total_count == shared.len() => shared[start..end].to_vec(),
        Err(shared) => shared
            .iter()
            .filter(|m| main_row(m))
            .skip(start)
            .take(end - start)
            .cloned()
            .collect(),
    };
    MessagePage {
        revision: None,
        messages,
        total_count,
        has_more: start > 0,
        next_offset: offset + (end - start),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn shared_and_one_shot_pages_agree_with_newest_duplicate_after_filtering() {
        let rows = Arc::new(
            ["a", "b", "a", "c", "d"]
                .into_iter()
                .enumerate()
                .map(|(i, id)| ClaudeMessage {
                    uuid: id.to_owned(),
                    is_sidechain: Some(i == 2 || i == 3),
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        );
        for exclude in [false, true] {
            assert_eq!(offset(&rows, "a", exclude), Some(2));
            for step in [0, 1, 2, 5, usize::MAX] {
                let shared = page(rows.clone(), step, 2, exclude);
                let owned = page(Arc::new((*rows).clone()), step, 2, exclude);
                assert_eq!(json!(shared), json!(owned));
                assert_eq!(shared.total_count, if exclude { 3 } else { 5 });
            }
        }
        assert_eq!(offset(&rows, "b", true), Some(1));
        assert_eq!(offset(&rows, "c", true), None);
        assert_eq!(page(rows, 1, 1, true).messages[0].uuid, "b");
    }

    #[test]
    fn charge_counts_unused_capacity_and_nested_metadata() {
        let mut rows = Vec::with_capacity(3);
        let budget = 3 * size_of::<ClaudeMessage>() + 100;
        rows.push(ClaudeMessage::default());
        assert!(charge(&rows, 0, budget).is_some());
        rows[0].source_execution = Some(json!({"nested":[{"output":"x".repeat(4096)}]}));
        assert!(charge(&rows, 0, budget).is_none());
    }

    #[test]
    #[serial_test::serial]
    fn a_late_compression_cannot_replace_newer_rows_or_repopulate_an_eviction() {
        let home = crate::test_utils::SandboxHome::new();
        let dir = home.path().join(".pi/agent/sessions/test");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("t.jsonl");
        fs::write(&file, "{}").unwrap();
        let key = ("pi".to_string(), file.to_string_lossy().into_owned());
        let version = Arc::new(Version::resolve(&key.0, &key.1).unwrap());
        let mut cache = Cache::new(2, BUDGET);
        let first = Arc::new(Vec::new());
        let second = Arc::new(Vec::new());
        let stale = Arc::downgrade(&first);
        let active = Arc::downgrade(&second);
        cache.put(
            key.clone(),
            (version, Cached::Packing(active.clone(), None)),
            50,
        );
        finish_packing(&mut cache, key.clone(), &stale, None, 50);
        assert!(matches!(cache.get(&key), Some((_, Cached::Packing(..)))));
        cache.remove(&key);
        finish_packing(&mut cache, key.clone(), &active, None, 50);
        assert!(cache.get(&key).is_none());
    }

    #[test]
    #[serial_test::serial]
    fn pi_branches_are_computed_before_merging_result_nodes() {
        let home = crate::test_utils::SandboxHome::new();
        let dir = home.path().join(".pi/agent/sessions/test");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("test.jsonl");
        let path = file.to_str().unwrap();
        let records = [
            json!({"type":"session","version":3,"id":"s","cwd":"/work"}),
            json!({"type":"message","id":"u","message":{"role":"user","content":"inspect"}}),
            json!({"type":"message","id":"a","parentId":"u","message":{"role":"assistant","content":[{"type":"toolCall","id":"c","name":"read","arguments":{}}]}}),
            json!({"type":"message","id":"r","parentId":"a","message":{"role":"toolResult","toolCallId":"c","toolName":"read","content":[{"type":"text","text":"answer"}]}}),
            json!({"type":"message","id":"b","parentId":"r","message":{"role":"assistant","content":[{"type":"text","text":"one"}]}}),
            json!({"type":"message","id":"t","parentId":"r","message":{"role":"user","content":"retry"}}),
        ];
        let write = |n| {
            fs::write(
                &file,
                records[..n]
                    .iter()
                    .map(serde_json::Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .unwrap();
        };
        write(records.len());
        let raw = load_non_claude_messages("pi", path).unwrap();
        let expected = crate::commands::session::conversation_branches_from_messages(&raw);
        assert_eq!(expected.points.len(), 1);
        let first = messages("pi", path, 200).unwrap();
        assert_eq!(first.messages.len(), 4);
        assert!(Arc::ptr_eq(
            &first.messages,
            &messages("pi", path, 0).unwrap().messages
        ));
        let actual = tauri::async_runtime::block_on(super::super::get_conversation_branches(
            "pi".into(),
            path.into(),
        ))
        .unwrap();
        assert_eq!(actual, expected);
        write(records.len() - 1);
        let after = tauri::async_runtime::block_on(super::super::get_conversation_branches(
            "pi".into(),
            path.into(),
        ))
        .unwrap();
        assert_eq!(after, ConversationBranches::default());
    }

    #[test]
    #[serial_test::serial]
    fn validates_before_reuse_and_rejects_deleted_files() {
        let home = crate::test_utils::SandboxHome::new();
        let dir = home.path().join(".pi/agent/sessions/test");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("test.jsonl");
        let path = file.to_str().unwrap();
        let data = |text: &str| {
            format!(
                "{}\n{}\n",
                json!({"type":"session","version":3,"id":"session","cwd":"/work/pi"}),
                json!({"type":"message","id":"one","message":{"role":"user","content":text}})
            )
        };
        fs::write(&file, data("before")).unwrap();
        let a = messages("pi", path, 0).unwrap().messages;
        assert_eq!(a.len(), 1);
        assert!(Arc::ptr_eq(&a, &messages("pi", path, 0).unwrap().messages));
        assert!(messages("ompi", path, 0).is_err());
        let replacement = dir.join("replacement");
        fs::write(&replacement, data("second")).unwrap();
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        fs::rename(&replacement, &file).unwrap();
        let b = messages("pi", path, 0).unwrap().messages;
        assert!(!Arc::ptr_eq(&a, &b));
        assert_eq!(b[0].content.as_ref().unwrap()[0]["text"], "second");
        fs::remove_file(&file).unwrap();
        assert!(messages("pi", path, 0).is_err());
    }
}
