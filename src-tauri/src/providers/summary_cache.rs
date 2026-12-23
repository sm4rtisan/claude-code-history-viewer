//! Small session summaries shared by discovery and the sidebar. Callers
//! still enumerate sessions and validate their locations on every request.
//! Keep only serialized metadata in memory, never a raw provider document.
use super::message_source::Version;
use crate::commands::session::index_cache::IndexCache;
use serde::{de::DeserializeOwned, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

pub(super) fn file<T>(
    provider: &'static str,
    path: &Path,
    load: impl FnOnce() -> Option<T>,
) -> Option<T>
where
    T: Serialize + DeserializeOwned,
{
    read(provider, path, || Version::file(path), load)
}

pub(super) fn read<T>(
    provider: &'static str,
    path: &Path,
    source: impl Fn() -> Option<Version>,
    load: impl FnOnce() -> Option<T>,
) -> Option<T>
where
    T: Serialize + DeserializeOwned,
{
    try_read(provider, path, source, || load().ok_or(())).ok()
}

const BUDGET: usize = 16 * 1024 * 1024;
type Key = (&'static str, &'static str, PathBuf);
type Summaries = IndexCache<Key, (Version, Arc<[u8]>)>;
static SUMMARIES: LazyLock<Mutex<Summaries>> =
    LazyLock::new(|| Mutex::new(Summaries::new(8192, BUDGET)));

/// A missing version, failed load or concurrent write never fills the cache.
/// Do not hold a lock across a provider callback, file I/O or deserialization.
pub(super) fn try_read<T, E>(
    provider: &'static str,
    path: &Path,
    source: impl Fn() -> Option<Version>,
    load: impl FnOnce() -> Result<T, E>,
) -> Result<T, E>
where
    T: Serialize + DeserializeOwned,
{
    try_read_with_fallback(provider, path, source, load, |_, _, _| false)
}

/// Some providers retain a known session in the sidebar if opening the
/// underlying file is temporarily denied. Never publish a failed read as a
/// new version. The fallback predicate only compares metadata.
pub(super) fn try_read_with_fallback<T, E>(
    provider: &'static str,
    path: &Path,
    source: impl Fn() -> Option<Version>,
    load: impl FnOnce() -> Result<T, E>,
    allow_previous: impl Fn(&E, &Version, &Version) -> bool,
) -> Result<T, E>
where
    T: Serialize + DeserializeOwned,
{
    let key = (provider, std::any::type_name::<T>(), path.to_owned());
    let version = source();
    let lookup = |error: Option<&E>| {
        let mut cache = SUMMARIES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(current) = version.as_ref() else {
            cache.remove(&key);
            return None;
        };
        let (old, bytes) = cache.get(&key)?;
        let matches = match error {
            None => current == old,
            Some(e) => allow_previous(e, old, current),
        };
        let found = matches.then(|| Arc::clone(bytes));
        drop(cache);
        serde_json::from_slice(&found?).ok()
    };
    if let Some(summary) = lookup(None) {
        return Ok(summary);
    }

    let summary = match load() {
        Ok(value) => value,
        Err(e) => return lookup(Some(&e)).ok_or(e),
    };
    if let Some(version) = version {
        if let Ok(bytes) = serde_json::to_vec(&summary) {
            let size = key.2.capacity() + bytes.len() + version.bytes();
            if size <= BUDGET && source().as_ref() == Some(&version) {
                let payload = Arc::from(bytes);
                SUMMARIES
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .put(key, (version, payload), size);
            }
        }
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::fs;

    #[test]
    fn only_stable_successful_summaries_are_reused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session");
        fs::write(&path, "one").unwrap();
        let builds = Cell::new(0);
        let read = |provider| {
            file(provider, &path, || {
                builds.set(builds.get() + 1);
                fs::read_to_string(&path).ok()
            })
        };
        assert_eq!(read("pi").as_deref(), Some("one"));
        assert_eq!(read("pi").as_deref(), Some("one"));
        assert_eq!(builds.get(), 1);
        assert_eq!(read("ompi").as_deref(), Some("one"));
        assert_eq!(builds.get(), 2);

        fs::write(&path, "second").unwrap();
        assert_eq!(read("pi").as_deref(), Some("second"));
        fs::remove_file(&path).unwrap();
        assert_eq!(read("pi"), None);
        fs::write(&path, "retry").unwrap();
        assert!(file::<String>("pi", &path, || None).is_none());
        assert_eq!(read("pi").as_deref(), Some("retry"));
        assert_eq!(builds.get(), 5);
    }

    #[test]
    fn a_permission_fallback_cannot_mask_a_replacement_or_sidecar_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events");
        let other = dir.path().join("workspace");
        fs::write(&path, "one").unwrap();
        let source = || Version::file(&path)?.optional(other.clone());
        let read = || read("sidebar", &path, source, || fs::read_to_string(&path).ok());
        assert_eq!(read().as_deref(), Some("one"));
        let version = source().unwrap();
        assert!(version.same_file_and_sidecars(&version));
        fs::write(&other, "new name").unwrap();
        let denied = || {
            try_read_with_fallback::<String, _>(
                "sidebar",
                &path,
                source,
                || Err(std::io::ErrorKind::PermissionDenied),
                |_, old, current| old.same_file_and_sidecars(current),
            )
        };
        assert!(denied().is_err());
        assert_eq!(read().as_deref(), Some("one"));
        let replacement = dir.path().join("other");
        fs::write(&replacement, "two").unwrap();
        fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(path.metadata().unwrap().modified().unwrap())
            .unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert!(denied().is_err());
        assert_eq!(read().as_deref(), Some("two"));
    }

    #[test]
    fn discard_a_summary_if_any_input_changes_during_its_read() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.json");
        fs::write(&file, "ok").unwrap();
        let extra = file.with_extension("metadata");
        let version = || Version::file(&file)?.optional(extra.clone());
        let first = read("test", &file, version, || {
            fs::write(&extra, "title").unwrap();
            Some(String::from("untitled"))
        });
        assert_eq!(first.as_deref(), Some("untitled"));
        let next = read("test", &file, version, || fs::read_to_string(&extra).ok());
        assert_eq!(next.as_deref(), Some("title"));
        fs::remove_file(&extra).unwrap();
        let last = read("test", &file, version, || Some(String::from("other")));
        assert_eq!(last.as_deref(), Some("other"));
    }
}
