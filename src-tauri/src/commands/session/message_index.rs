//! Byte ranges for a validated, immutable prefix of one transcript.
//! Cache positions only. A page always reopens the file through the normal
//! history reader, and no mapping, file handle or message outlives the read.

use super::index_cache::IndexCache;
use super::load::classify_line_with_buffer;
use crate::commands::stats::session_files::{self, FileVersion};
use crate::models::MessageRevision;
use crate::utils::find_line_ranges;
use memmap2::Mmap;
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

const MAX_INDEX_BYTES: usize = 16 * 1024 * 1024;
const BLOCK_SIZE: usize = 1024 * 1024;

fn block_hash(block: &[u8]) -> [u8; 32] {
    Sha256::digest(block).into()
}

type Indexes = IndexCache<(FileVersion, bool), Arc<MessageIndex>>;
static INDEXES: LazyLock<Mutex<Indexes>> =
    LazyLock::new(|| Mutex::new(IndexCache::new(128, MAX_INDEX_BYTES)));

pub(super) struct MessageIndex {
    pub ranges: Vec<(usize, usize)>,
    pub visible: Vec<usize>,
    pub revision: MessageRevision,
    hashes: OnceLock<Vec<[u8; 32]>>,
    len: usize,
    terminated: bool,
}

impl MessageIndex {
    fn bytes(&self) -> usize {
        self.ranges.capacity() * size_of::<(usize, usize)>()
            + self.visible.capacity() * size_of::<usize>()
            + self.len.div_ceil(BLOCK_SIZE) * size_of::<[u8; 32]>()
    }

    /// A single-page refresh has nothing to reuse on the client. Only
    /// fingerprint a prefix once the user has expanded beyond one request.
    pub fn remember_prefix(&self, data: &[u8]) {
        if self.terminated {
            self.hashes
                .get_or_init(|| data.par_chunks(BLOCK_SIZE).map(block_hash).collect());
        }
    }

    /// Compare the complete prefix before reusing positions. The last
    /// partial block has to be hashed at the *old* length. Merely checking
    /// inode + growth misses in-place rewrites followed by appends.
    fn is_prefix(&self, data: &[u8], hashes: &OnceLock<Vec<[u8; 32]>>) -> bool {
        let Some(previous) = self.hashes.get() else {
            return false;
        };
        if !self.terminated || self.len >= data.len() {
            return false;
        }
        let current = hashes.get_or_init(|| data.par_chunks(BLOCK_SIZE).map(block_hash).collect());
        let complete = self.len / BLOCK_SIZE;
        previous[..complete] == current[..complete]
            && (self.len.is_multiple_of(BLOCK_SIZE)
                || previous[complete] == block_hash(&data[complete * BLOCK_SIZE..self.len]))
    }

    fn build(data: &[u8], exclude: bool, previous: Option<&Self>) -> Self {
        let hashes = OnceLock::new();
        let prior = previous.filter(|old| old.is_prefix(data, &hashes));
        let start = prior.map_or(0, |old| old.len);
        let mut ranges = prior.map_or_else(Vec::new, |old| old.ranges.clone());
        let offset = ranges.len();
        let mut visible = prior.map_or_else(Vec::new, |old| old.visible.clone());
        if start == 0 {
            ranges = find_line_ranges(data);
        } else {
            ranges.extend(
                find_line_ranges(&data[start..])
                    .into_iter()
                    .map(|(a, b)| (a + start, b + start)),
            );
        }
        // Keep original indices even for hidden lines: undated messages
        // inherit a timestamp from earlier records, including hidden ones.
        visible.par_extend(
            ranges[offset..]
                .par_iter()
                .enumerate()
                .map_init(Vec::new, |scratch, (i, &(a, b))| {
                    classify_line_with_buffer(&data[a..b], exclude, scratch).then_some(offset + i)
                })
                .flatten_iter(),
        );
        let revision = MessageRevision {
            id: uuid::Uuid::new_v4().to_string(),
            appended_to: prior.map(|old| old.revision.id.clone()),
        };
        Self {
            ranges,
            visible,
            revision,
            hashes,
            len: data.len(),
            terminated: data.ends_with(b"\n"),
        }
    }
}

#[allow(unsafe_code)]
pub(super) fn open(path: &Path, exclude: bool) -> Result<(Mmap, Arc<MessageIndex>), String> {
    let file = session_files::open_history_file(path)
        .map_err(|e| format!("Failed to open session file: {e}"))?;
    let version = FileVersion::current(&file);
    // SAFETY: Read-only mapping of a regular, append-only transcript.
    // The mapping is local to this read, never held in the shared cache.
    let data = unsafe { Mmap::map(&file) }
        .map_err(|e| format!("Failed to memory-map session file: {e}"))?;
    let key = version
        .filter(|v| v.len == data.len() as u64)
        .map(|v| (v, exclude));
    let previous = if let Some(key) = key {
        let mut cache = INDEXES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(index) = cache.get(&key) {
            return Ok((data, index.clone()));
        }
        let existing = cache
            .iter()
            .find(|((version, filter), _)| version.id == key.0.id && *filter == exclude)
            .map(|(_, index)| index.clone());
        existing
    } else {
        None
    };

    let index = Arc::new(MessageIndex::build(&data, exclude, previous.as_deref()));
    if let Some(key) =
        key.filter(|_| index.bytes() <= MAX_INDEX_BYTES && FileVersion::current(&file) == version)
    {
        let mut cache = INDEXES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Two readers can race to build an index. Never hold the lock
        // during I/O, parsing, or waiting for the Rayon pool.
        if let Some(existing) = cache.get(&key) {
            return Ok((data, existing.clone()));
        }
        cache.put(key, index.clone(), index.bytes());
    }
    Ok((data, index))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    #[test]
    fn only_an_unchanged_complete_prefix_can_extend_a_page_revision() {
        let main = b"{\"uuid\":\"u\",\"type\":\"user\",\"sessionId\":\"s\"}\n";
        let mut data = vec![b' '; BLOCK_SIZE + 17];
        data.extend_from_slice(main);
        let old = MessageIndex::build(&data, false, None);
        assert!(old.hashes.get().is_none());
        old.remember_prefix(&data);
        data.extend_from_slice(main);
        let grown = MessageIndex::build(&data, false, Some(&old));
        assert_eq!(grown.revision.appended_to.as_ref(), Some(&old.revision.id));
        assert_eq!(grown.visible, vec![0, 1]);
        assert_eq!(grown.ranges, find_line_ranges(&data));
        data[0] = b'x';
        let replaced = MessageIndex::build(&data, false, Some(&old));
        assert!(replaced.revision.appended_to.is_none());
        assert_eq!(replaced.visible, vec![1]);

        let partial = MessageIndex::build(&main[..12], false, None);
        partial.remember_prefix(&main[..12]);
        let complete = MessageIndex::build(main, false, Some(&partial));
        assert!(complete.revision.appended_to.is_none());
        assert_eq!(complete.visible, vec![0]);
    }

    #[test]
    fn versions_and_sidechain_filters_have_separate_indexes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("transcript.jsonl");
        let main = r#"{"uuid":"msg1","type":"user","sessionId":"s"}"#;
        let side = r#"{"uuid":"msg2","type":"user","sessionId":"s","isSidechain":true}"#;
        fs::write(&path, format!("{main}\r\n\n{side}")).unwrap();
        let (_, first) = open(&path, true).unwrap();
        assert_eq!(first.visible, vec![0]);
        assert!(Arc::ptr_eq(&first, &open(&path, true).unwrap().1));
        assert_eq!(open(&path, false).unwrap().1.visible, vec![0, 1]);

        writeln!(
            fs::OpenOptions::new().append(true).open(&path).unwrap(),
            "\n{main}"
        )
        .unwrap();
        let (_, appended) = open(&path, true).unwrap();
        assert_eq!(appended.visible, vec![0, 2]);
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let replacement = temp.path().join("replacement");
        let mut file = fs::File::create(&replacement).unwrap();
        writeln!(file, "{main}\r\n\n{side}\n{}", " ".repeat(main.len())).unwrap();
        file.set_modified(modified).unwrap();
        drop(file);
        fs::rename(&replacement, &path).unwrap();
        assert_eq!(open(&path, true).unwrap().1.visible, vec![0]);
    }
}
