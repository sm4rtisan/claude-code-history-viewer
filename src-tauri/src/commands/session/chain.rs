//! Cross-file session chain resolution.
//!
//! Claude Code sometimes auto-continues a conversation that ran out of context
//! by starting a brand-new session file rather than compacting in place: the
//! new file's `compact_boundary` system event carries a `logicalParentUuid`
//! that points at the last message of the OLD file, not at anything in the
//! new one. The rest of the app (session list, message loading) only ever
//! looks at one file at a time, so that earlier half of the conversation was
//! invisible in the viewer even though it's still on disk.
//!
//! This module detects that dangling link and walks it backward to the
//! originating file(s), purely for display — nothing here reads or writes
//! anything on disk beyond the existing `.jsonl` files.

use super::index_cache::IndexCache;
use aho_corasick::AhoCorasick;
use lru::LruCache;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use rayon::prelude::*;

use crate::commands::stats::session_files::{self, FileVersion};

/// A regular `.jsonl` file in the project directory: never a symlink, so a
/// planted link can't pull a file outside the project root into chain scans,
/// and never anything else named like a session (a FIFO would block the scan
/// that opens it).
fn is_regular_jsonl(path: &Path) -> bool {
    path.extension().and_then(|s| s.to_str()) == Some("jsonl")
        && session_files::is_regular_file(path)
}

/// Hard cap on how many hops `resolve_session_chain` will follow. Guards
/// against a pathological or corrupted `logicalParentUuid` cycle; no real
/// Claude Code conversation should ever chain this deep.
const MAX_CHAIN_HOPS: usize = 50;

// The no-boundary case requires no directory scan. Cache it per *file*
// (including negative answers), separately from cross-file relationships.
type BoundaryCache = LruCache<FileVersion, Option<String>>;
static BOUNDARIES: LazyLock<Mutex<BoundaryCache>> = LazyLock::new(|| {
    Mutex::new(LruCache::new(
        NonZeroUsize::new(16_384).expect("nonzero capacity"),
    ))
});

type Snapshot = Vec<(PathBuf, Option<FileVersion>)>;
type BranchPoints = Vec<(String, bool)>;

#[derive(Default)]
struct ChainIndex {
    snapshot: Snapshot,
    // Only the small set of dangling references needs an owner lookup.
    targets: HashSet<String>,
    // For each version scanned against exactly these targets, store the
    // targets it owns and whether it continued after each. Includes misses.
    matches: HashMap<FileVersion, BranchPoints>,
    parents: HashMap<PathBuf, PathBuf>,
    superseded: HashSet<PathBuf>,
}

// Each source contributes a path, a signature, and any matching references.
type ProjectCache = IndexCache<PathBuf, Arc<ChainIndex>>;
static PROJECTS: LazyLock<Mutex<ProjectCache>> =
    LazyLock::new(|| Mutex::new(IndexCache::new(16, 32_768)));

#[derive(serde::Deserialize)]
struct BoundaryClassifier {
    #[serde(rename = "type")]
    message_type: String,
    subtype: Option<String>,
    uuid: Option<String>,
    #[serde(rename = "logicalParentUuid")]
    logical_parent_uuid: Option<String>,
    #[serde(rename = "isSidechain")]
    is_sidechain: Option<bool>,
}

#[allow(unsafe_code)]
fn scan<T>(
    path: &Path,
    version: Option<FileVersion>,
    root: Option<&Path>,
    read: impl FnOnce(&[u8]) -> T,
) -> Option<T> {
    let file = match root {
        Some(root) => session_files::open_session_file(path, root).ok()?.0,
        None => session_files::open_history_file(path).ok()?,
    };
    // SAFETY: this is a read-only, short-lived view of a regular append-only
    // session. Do not publish a result for an older version after a change.
    let data = unsafe { memmap2::Mmap::map(&file) }.ok()?;
    let result = read(&data);
    (version.is_none() || FileVersion::current(&file) == version).then_some(result)
}

fn records(data: &[u8]) -> impl Iterator<Item = BoundaryClassifier> + '_ {
    data.split(|&b| b == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
}

// An error denotes a failed read. Never cache that as a missing boundary.
fn dangling_parent(
    path: &Path,
    version: Option<FileVersion>,
    root: Option<&Path>,
) -> Result<Option<String>, ()> {
    if let Some(version) = version {
        if let Some(parent) = BOUNDARIES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&version)
            .cloned()
        {
            return Ok(parent);
        }
    }
    let parent = scan(path, version, root, |data| {
        memchr::memmem::find(data, b"compact_boundary")?;
        let mut own = HashSet::new();
        let mut references = Vec::new();
        for entry in records(data) {
            if let Some(uuid) = entry.uuid {
                own.insert(uuid);
            }
            if entry.message_type == "system"
                && entry.subtype.as_deref() == Some("compact_boundary")
            {
                if let Some(parent) = entry.logical_parent_uuid {
                    references.push(parent);
                }
            }
        }
        references.into_iter().find(|uuid| !own.contains(uuid))
    })
    .ok_or(())?;
    if let Some(version) = version.filter(|_| parent.as_ref().is_none_or(|id| id.len() <= 256)) {
        BOUNDARIES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .put(version, parent.clone());
    }
    Ok(parent)
}

// Look for all references in one pass per candidate, not one pass per
// missing parent. The byte matcher only rejects files. The final decision
// always uses top-level JSON fields and tolerates whitespace and escapes.
fn branch_points(
    data: &[u8],
    targets: &HashSet<String>,
    matcher: Option<&AhoCorasick>,
) -> BranchPoints {
    if matcher.is_some_and(|m| !m.is_match(data)) {
        return vec![];
    }
    let mut positions = HashMap::new();
    let mut last_turn = 0;
    for (i, entry) in records(data).enumerate() {
        if !entry.is_sidechain.unwrap_or(false)
            && matches!(entry.message_type.as_str(), "user" | "assistant")
        {
            last_turn = i;
        }
        if let Some(uuid) = entry.uuid.filter(|uuid| targets.contains(uuid)) {
            positions.entry(uuid).or_insert(i);
        }
    }
    positions
        .into_iter()
        .map(|(uuid, i)| (uuid, last_turn > i))
        .collect()
}

fn project_index(root: &Path) -> Arc<ChainIndex> {
    let Ok(entries) = fs::read_dir(root) else {
        return Arc::default();
    };
    let mut snapshot = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| is_regular_jsonl(path))
        .map(|path| {
            let version = FileVersion::at(&path);
            (path, version)
        })
        .collect::<Snapshot>();
    snapshot.sort_unstable_by(|left, right| left.0.cmp(&right.0));

    let previous = PROJECTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(root)
        .cloned();
    if let Some(old) = &previous {
        if old.snapshot == snapshot {
            return old.clone();
        }
    }
    // All entries here are direct children. Resolve their common folder once,
    // then validate each opened file against this same canonical root.
    let Ok(canonical_root) = root.canonicalize() else {
        return Arc::default();
    };
    let references: Vec<_> = snapshot
        .par_iter()
        .map(|(path, version)| dangling_parent(path, *version, Some(&canonical_root)))
        .collect();
    let targets: HashSet<_> = references.iter().flatten().flatten().cloned().collect();
    let mut cacheable = references.iter().all(Result::is_ok)
        && snapshot.iter().all(|(_, v)| v.is_some())
        && targets.iter().all(|id| id.len() <= 256);
    let mut index = ChainIndex {
        snapshot,
        targets,
        ..ChainIndex::default()
    };

    if !index.targets.is_empty() {
        let same_targets = previous.as_ref().filter(|old| old.targets == index.targets);
        // A UUID can itself be escaped in JSON. Include Unicode escapes
        // in the filter, and bypass it for nonstandard IDs.
        let matcher = index
            .targets
            .iter()
            .all(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
            .then(|| AhoCorasick::new(index.targets.iter().map(String::as_str).chain([r"\u"])).ok())
            .flatten();
        let hits: Vec<_> = index
            .snapshot
            .par_iter()
            .map(|(path, version)| {
                if let Some(found) = version.and_then(|v| same_targets?.matches.get(&v)) {
                    return Some(found.clone());
                }
                scan(path, *version, Some(&canonical_root), |data| {
                    branch_points(data, &index.targets, matcher.as_ref())
                })
            })
            .collect();

        let mut owners = HashMap::new();
        for ((path, version), hits) in index.snapshot.iter().zip(hits) {
            let Some(found) = hits else {
                cacheable = false;
                continue;
            };
            for (uuid, continued) in &found {
                owners.entry(uuid.clone()).or_insert((path, *continued));
            }
            if let Some(v) = version {
                index.matches.insert(*v, found);
            }
        }
        let mut active = HashSet::new();
        for ((child, _), reference) in index.snapshot.iter().zip(references) {
            let Some((parent, continued)) =
                reference.ok().flatten().and_then(|uuid| owners.get(&uuid))
            else {
                continue;
            };
            index.parents.insert(child.clone(), (*parent).clone());
            if *continued {
                active.insert(*parent);
            }
        }
        index.superseded = index
            .parents
            .values()
            .filter(|p| !active.contains(p))
            .cloned()
            .collect();
    }
    let index = Arc::new(index);
    if cacheable {
        PROJECTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .put(root.to_path_buf(), index.clone(), index.snapshot.len());
    }
    index
}

/// Resolve history oldest first. Ordinary session opens never enumerate
/// siblings. A dangling parent requires a fresh directory snapshot because
/// a missing predecessor may have appeared since the last lookup.
pub fn resolve_session_chain(session_path: &Path) -> Vec<PathBuf> {
    let mut chain = vec![session_path.to_path_buf()];
    let Some(root) = session_path.parent() else {
        return chain;
    };
    if dangling_parent(session_path, FileVersion::at(session_path), None)
        .ok()
        .flatten()
        .is_none()
    {
        return chain;
    }
    let index = project_index(root);
    let mut current = session_path;
    for _ in 0..MAX_CHAIN_HOPS {
        let Some(parent) = index.parents.get(current) else {
            break;
        };
        if chain.contains(parent) {
            break;
        }
        chain.push(parent.clone());
        current = parent;
    }
    chain.reverse();
    chain
}

/// Hide a predecessor only if it stopped receiving main-conversation
/// turns after every referenced branch point.
pub fn superseded_chain_paths(project_root: &Path) -> HashSet<PathBuf> {
    project_index(project_root).superseded.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_file(dir: &TempDir, name: &str, content: &str) -> PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn matches_only_the_top_level_uuid_and_tracks_project_changes() {
        let dir = TempDir::new().unwrap();
        let older = write_file(
            &dir,
            "a.jsonl",
            "{\"type\":\"user\",\"sessionId\":\"s\",\"uuid\" : \"first\"}\n",
        );
        let child = write_file(&dir, "c.jsonl", concat!(
            "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary\",\"logicalParentUuid\":\"first\"}\n",
            "{\"type\":\"user\",\"sessionId\":\"s\",\"uuid\":\"second\"}\n"));
        assert_eq!(
            superseded_chain_paths(dir.path()),
            HashSet::from([older.clone()])
        );
        assert_eq!(
            resolve_session_chain(&child),
            vec![older.clone(), child.clone()]
        );
        let path = child.to_string_lossy().into_owned();
        let offset =
            super::super::load::get_session_message_offset(path, "first".into(), Some(true));
        assert_eq!(offset.unwrap(), Some(1));

        use std::io::Write;
        let mut file = fs::OpenOptions::new().append(true).open(&older).unwrap();
        writeln!(file, r#"{{"type":"assistant","uuid":"continues"}}"#).unwrap();
        drop(file);
        assert!(superseded_chain_paths(dir.path()).is_empty());
        fs::remove_file(&older).unwrap();
        write_file(
            &dir,
            "b.jsonl",
            r#"{"type":"user","uuid":"other","message":{"uuid":"first"}}"#,
        );
        assert_eq!(resolve_session_chain(&child), vec![child]);
        assert!(superseded_chain_paths(dir.path()).is_empty());
    }

    #[test]
    fn no_chain_for_a_normal_session() {
        let dir = TempDir::new().unwrap();
        let path = write_file(
            &dir,
            "a.jsonl",
            "{\"uuid\":\"u1\",\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
        );
        let chain = resolve_session_chain(&path);
        assert_eq!(chain, vec![path]);
    }

    /// A symlinked `.jsonl` inside the project dir must never be followed:
    /// neither as a chain predecessor nor as a superseded candidate.
    #[cfg(unix)]
    #[test]
    fn chain_scans_ignore_symlinked_jsonl() {
        let outside = TempDir::new().unwrap();
        let real_older = write_file(
            &outside,
            "older.jsonl",
            "{\"uuid\":\"tail-uuid\",\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[]}}\n",
        );

        let dir = TempDir::new().unwrap();
        let link = dir.path().join("older.jsonl");
        std::os::unix::fs::symlink(&real_older, &link).unwrap();
        let newer = write_file(
            &dir,
            "newer.jsonl",
            concat!(
                "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary-1\",",
                "\"logicalParentUuid\":\"tail-uuid\"}\n",
                "{\"uuid\":\"u2\",\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"continuing\"}}\n",
            ),
        );

        assert_eq!(resolve_session_chain(&newer), vec![newer.clone()]);
        let superseded = superseded_chain_paths(dir.path());
        assert!(superseded.is_empty(), "got {superseded:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_project_root_keeps_the_callers_chain_paths() {
        let project = TempDir::new().unwrap();
        let aliases = TempDir::new().unwrap();
        let root = aliases.path().join("linked-project");
        std::os::unix::fs::symlink(project.path(), &root).unwrap();
        write_file(
            &project,
            "first.jsonl",
            r#"{"type":"user","uuid":"earlier"}"#,
        );
        write_file(
            &project,
            "second.jsonl",
            r#"{"type":"system","subtype":"compact_boundary","logicalParentUuid":"earlier"}"#,
        );
        let first = root.join("first.jsonl");
        let second = root.join("second.jsonl");
        assert_eq!(
            superseded_chain_paths(&root),
            HashSet::from([first.clone()])
        );
        assert_eq!(resolve_session_chain(&second), vec![first, second]);
    }

    #[test]
    fn resolves_a_two_hop_chain() {
        let dir = TempDir::new().unwrap();
        let older = write_file(
            &dir,
            "older.jsonl",
            "{\"uuid\":\"tail-uuid\",\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[]}}\n",
        );
        let newer = write_file(
            &dir,
            "newer.jsonl",
            concat!(
                "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary-1\",",
                "\"logicalParentUuid\":\"tail-uuid\"}\n",
                "{\"uuid\":\"u2\",\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"continuing\"}}\n",
            ),
        );

        let chain = resolve_session_chain(&newer);
        assert_eq!(chain, vec![older, newer]);
    }

    #[test]
    fn stops_when_the_parent_uuid_is_nowhere_to_be_found() {
        let dir = TempDir::new().unwrap();
        let newer = write_file(
            &dir,
            "orphan.jsonl",
            concat!(
                "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary-1\",",
                "\"logicalParentUuid\":\"missing-uuid\"}\n",
                "{\"uuid\":\"u2\",\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
            ),
        );

        let chain = resolve_session_chain(&newer);
        assert_eq!(chain, vec![newer]);
    }

    #[test]
    fn invalidates_cache_when_a_missing_predecessor_appears() {
        let dir = TempDir::new().unwrap();
        let newer = write_file(
            &dir,
            "newer.jsonl",
            concat!(
                "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary-1\",",
                "\"logicalParentUuid\":\"tail-uuid\"}\n",
                "{\"uuid\":\"u2\",\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"continuing\"}}\n",
            ),
        );

        assert_eq!(resolve_session_chain(&newer), vec![newer.clone()]);

        let older = write_file(
            &dir,
            "older.jsonl",
            "{\"uuid\":\"tail-uuid\",\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[]}}\n",
        );

        assert_eq!(resolve_session_chain(&newer), vec![older, newer]);
    }

    #[test]
    fn stops_at_a_cycle_without_repeating_files() {
        let dir = TempDir::new().unwrap();
        let first = write_file(
            &dir,
            "first.jsonl",
            concat!(
                "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary-a\",",
                "\"logicalParentUuid\":\"uuid-b\"}\n",
                "{\"uuid\":\"uuid-a\",\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"a\"}}\n",
            ),
        );
        let second = write_file(
            &dir,
            "second.jsonl",
            concat!(
                "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary-b\",",
                "\"logicalParentUuid\":\"uuid-a\"}\n",
                "{\"uuid\":\"uuid-b\",\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"b\"}}\n",
            ),
        );

        assert_eq!(resolve_session_chain(&second), vec![first, second]);
    }

    #[test]
    fn respects_the_maximum_chain_hop_limit() {
        let dir = TempDir::new().unwrap();
        let mut paths = Vec::new();
        for index in 0..=MAX_CHAIN_HOPS {
            let boundary = if index == 0 {
                String::new()
            } else {
                format!(
                    "{{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary-{index}\",\"logicalParentUuid\":\"uuid-{}\"}}\n",
                    index - 1
                )
            };
            let content = format!(
                "{boundary}{{\"uuid\":\"uuid-{index}\",\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"{index}\"}}}}\n"
            );
            paths.push(write_file(&dir, &format!("chain-{index}.jsonl"), &content));
        }

        let chain = resolve_session_chain(paths.last().unwrap());
        assert_eq!(chain.len(), MAX_CHAIN_HOPS + 1);
    }

    #[test]
    fn superseded_paths_hides_only_non_leaf_files() {
        let dir = TempDir::new().unwrap();
        let older = write_file(
            &dir,
            "older.jsonl",
            "{\"uuid\":\"tail-uuid\",\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[]}}\n",
        );
        let newer = write_file(
            &dir,
            "newer.jsonl",
            concat!(
                "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary-1\",",
                "\"logicalParentUuid\":\"tail-uuid\"}\n",
                "{\"uuid\":\"u2\",\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"continuing\"}}\n",
            ),
        );
        let unrelated = write_file(
            &dir,
            "unrelated.jsonl",
            "{\"uuid\":\"u3\",\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
        );

        let superseded = superseded_chain_paths(dir.path());
        assert!(superseded.contains(&older));
        assert!(!superseded.contains(&newer));
        assert!(!superseded.contains(&unrelated));
    }

    #[test]
    fn superseded_paths_hides_an_inactive_parent_with_multiple_direct_children() {
        let dir = TempDir::new().unwrap();
        let parent = write_file(
            &dir,
            "parent.jsonl",
            "{\"uuid\":\"tail-uuid\",\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[]}}\n",
        );
        let first_child = write_file(
            &dir,
            "first-child.jsonl",
            concat!(
                "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary-1\",",
                "\"logicalParentUuid\":\"tail-uuid\"}\n",
                "{\"uuid\":\"u1\",\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"first\"}}\n",
            ),
        );
        let second_child = write_file(
            &dir,
            "second-child.jsonl",
            concat!(
                "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary-2\",",
                "\"logicalParentUuid\":\"tail-uuid\"}\n",
                "{\"uuid\":\"u2\",\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"second\"}}\n",
            ),
        );

        let superseded = superseded_chain_paths(dir.path());
        assert!(superseded.contains(&parent));
        assert!(!superseded.contains(&first_child));
        assert!(!superseded.contains(&second_child));
    }

    #[test]
    fn superseded_paths_keeps_an_active_parent_with_multiple_direct_children() {
        let dir = TempDir::new().unwrap();
        let parent = write_file(
            &dir,
            "parent.jsonl",
            concat!(
                "{\"uuid\":\"tail-uuid\",\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[]}}\n",
                "{\"uuid\":\"later-user\",\"type\":\"user\",\"isSidechain\":false,",
                "\"message\":{\"role\":\"user\",\"content\":\"still active\"}}\n",
            ),
        );
        let first_child = write_file(
            &dir,
            "first-child.jsonl",
            concat!(
                "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary-1\",",
                "\"logicalParentUuid\":\"tail-uuid\"}\n",
                "{\"uuid\":\"u1\",\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"first\"}}\n",
            ),
        );
        let second_child = write_file(
            &dir,
            "second-child.jsonl",
            concat!(
                "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary-2\",",
                "\"logicalParentUuid\":\"tail-uuid\"}\n",
                "{\"uuid\":\"u2\",\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"second\"}}\n",
            ),
        );

        let superseded = superseded_chain_paths(dir.path());
        assert!(!superseded.contains(&parent));
        assert!(!superseded.contains(&first_child));
        assert!(!superseded.contains(&second_child));
    }

    #[test]
    fn superseded_paths_keeps_a_parent_that_continues_after_the_branch_point() {
        let dir = TempDir::new().unwrap();
        let parent = write_file(
            &dir,
            "parent.jsonl",
            concat!(
                "{\"uuid\":\"tail-uuid\",\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[]}}\n",
                "{\"uuid\":\"later-user\",\"type\":\"user\",\"isSidechain\":false,",
                "\"message\":{\"role\":\"user\",\"content\":\"still active\"}}\n",
            ),
        );
        let child = write_file(
            &dir,
            "child.jsonl",
            concat!(
                "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary-1\",",
                "\"logicalParentUuid\":\"tail-uuid\"}\n",
                "{\"uuid\":\"u2\",\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"branch\"}}\n",
            ),
        );

        let superseded = superseded_chain_paths(dir.path());
        assert!(!superseded.contains(&parent));
        assert!(!superseded.contains(&child));
    }

    #[test]
    fn superseded_paths_still_hides_each_predecessor_in_a_linear_chain() {
        let dir = TempDir::new().unwrap();
        let oldest = write_file(
            &dir,
            "oldest.jsonl",
            "{\"uuid\":\"old-tail\",\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[]}}\n",
        );
        let middle = write_file(
            &dir,
            "middle.jsonl",
            concat!(
                "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary-1\",",
                "\"logicalParentUuid\":\"old-tail\"}\n",
                "{\"uuid\":\"middle-tail\",\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[]}}\n",
            ),
        );
        let newest = write_file(
            &dir,
            "newest.jsonl",
            concat!(
                "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary-2\",",
                "\"logicalParentUuid\":\"middle-tail\"}\n",
                "{\"uuid\":\"new-user\",\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"latest\"}}\n",
            ),
        );

        let superseded = superseded_chain_paths(dir.path());
        assert!(superseded.contains(&oldest));
        assert!(superseded.contains(&middle));
        assert!(!superseded.contains(&newest));
    }
}
