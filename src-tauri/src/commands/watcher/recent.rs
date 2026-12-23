//! Some stores have no routable native event. Others may lag under
//! filesystem churn (#911). Reconcile a bounded set of recently displayed
//! files and the inputs of open desktop sessions.
//! No open handles, recursive walks, IPC requests or timers while idle.

use super::{watched_file_signatures, DebouncedEvent, DebouncedEventKind, FileVersion};
use crate::commands::stats::session_files::FileId;
use crate::providers::message_source::{LiveInputs, Version};
use lru::LruCache;
use std::collections::HashMap;
#[cfg(any(test, target_os = "macos"))]
use std::fs;
use std::num::NonZeroUsize;
#[cfg(target_os = "macos")]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

const MAX_FILES: usize = 8;
const LIFETIME: Duration = Duration::from_secs(300);
const INTERVAL: Duration = Duration::from_secs(2);

enum View {
    File(PathBuf),
    Session(String, LiveInputs),
    Forget(String),
}

pub(crate) struct Subscription {
    sender: SyncSender<View>,
    desktop: bool,
    pub(super) no_roots: bool,
}

pub(crate) type Listener = Arc<Subscription>;
static LISTENERS: Mutex<Vec<Weak<Subscription>>> = Mutex::new(Vec::new());

/// Page reads already have a validated list of inputs. Never resolve that
/// list again on a timer (a directory may contain thousands of events).
pub(crate) fn viewed_source(session: &str, version: &Version) {
    if Path::new(session)
        .extension()
        .is_some_and(|ext| ext == "jsonl")
    {
        return;
    }
    notify_listeners(|listener| {
        if listener.desktop {
            if let Some(inputs) = version.live_inputs() {
                let _ = listener
                    .sender
                    .try_send(View::Session(session.to_owned(), inputs));
            }
        }
    });
}

/// Stop checking files of a removed claude.ai export.
pub(crate) fn forget(prefix: &str) {
    notify_listeners(|listener| {
        if listener.desktop {
            let _ = listener.sender.try_send(View::Forget(prefix.to_owned()));
        }
    });
}

/// Called only after a successful page read. Never block a reader behind
/// directory I/O, or keep a stopped watcher alive.
pub(crate) fn viewed(path: &str) {
    if Path::new(path).extension().is_none_or(|ext| ext != "jsonl") {
        return;
    }
    notify_listeners(|listener| {
        let _ = listener.sender.try_send(View::File(PathBuf::from(path)));
    });
}

fn notify_listeners(send: impl Fn(&Subscription)) {
    let mut listeners = LISTENERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    listeners.retain(|weak| {
        let Some(listener) = weak.upgrade() else {
            return false;
        };
        send(&listener);
        true
    });
}

pub(crate) fn listen(
    roots: &[PathBuf],
    emit: impl Fn(&DebouncedEvent) + Send + 'static,
    opened: Option<impl Fn(&str) + Send + 'static>,
    selected: Selections,
) -> Option<Listener> {
    let mut recent = Recent::new(roots);
    recent.selected = selected;
    let (send, receive) = mpsc::sync_channel(2 * MAX_FILES);
    let listener = Arc::new(Subscription {
        sender: send,
        desktop: opened.is_some(),
        no_roots: roots.is_empty(),
    });
    let live = Arc::downgrade(&listener);
    std::thread::Builder::new()
        .name("recent-logs".into())
        .spawn(move || {
            let mut next = Instant::now() + INTERVAL;
            loop {
                if recent.files.is_empty() && recent.sessions.is_empty() {
                    let Ok(path) = receive.recv() else { break };
                    recent.register(path, Instant::now());
                    next = Instant::now() + INTERVAL;
                } else if Instant::now() >= next {
                    if live.strong_count() == 0 {
                        break;
                    }
                    let emit_file = |event: &DebouncedEvent| {
                        if live.strong_count() > 0 {
                            emit(event);
                        }
                    };
                    if let Some(notify) = &opened {
                        recent.check_sessions(Instant::now(), &emit_file, |session| {
                            if live.strong_count() > 0 {
                                notify(session);
                            }
                        });
                    }
                    recent.check(Instant::now(), &emit_file);
                    next = Instant::now() + INTERVAL;
                } else {
                    match receive.recv_timeout(next.saturating_duration_since(Instant::now())) {
                        Ok(path) => recent.register(path, Instant::now()),
                        Err(RecvTimeoutError::Disconnected) => break,
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                }
            }
        })
        .map_err(|error| log::warn!("Recent log checks unavailable: {error}"))
        .ok()?;
    let mut listeners = LISTENERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    listeners.retain(|entry| entry.strong_count() > 0);
    listeners.push(Arc::downgrade(&listener));
    Some(listener)
}

struct Entry {
    // Keep the UI key distinct from the canonical path used for stat calls.
    key: PathBuf,
    viewed: Instant,
    version: Option<FileVersion>,
    directory: Directory,
}

impl Entry {
    fn selected(&self, windows: &Selections) -> bool {
        self.key.to_str().is_some_and(|key| windows.contains(key))
    }
}

struct Session {
    viewed: Instant,
    inputs: LiveInputs,
    // Stop if the folder that held a validated input has been displaced.
    parents: Vec<(PathBuf, FileId)>,
}

impl Session {
    fn new(inputs: LiveInputs, viewed: Instant) -> Option<Self> {
        let mut parents = Vec::new();
        for (path, _) in &inputs.files {
            if cfg!(windows) && super::is_network_path(&path.to_string_lossy()) {
                return None;
            }
            let parent = path.parent()?;
            if !parents.iter().any(|(p, _)| p == parent) {
                parents.push((parent.to_owned(), FileVersion::directory(parent)?.id));
            }
        }
        Some(Self {
            viewed,
            inputs,
            parents,
        })
    }
}

/// One opaque key per desktop window. The watcher does not resolve these
/// as paths. It can only retain inputs registered by a successful page read.
#[derive(Clone, Default)]
pub(crate) struct Selections(Arc<Mutex<HashMap<String, String>>>);

impl Selections {
    pub(crate) fn set(&self, window: &str, key: Option<String>) {
        let mut selected = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(key) = key {
            selected.insert(window.to_owned(), key);
        } else {
            selected.remove(window);
        }
    }

    fn contains(&self, key: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .any(|id| id == key)
    }
}

struct Recent {
    selected: Selections,
    roots: Vec<PathBuf>,
    files: LruCache<PathBuf, Entry>,
    sessions: LruCache<String, Session>,
}

impl Recent {
    fn new(roots: &[PathBuf]) -> Self {
        Self {
            selected: Selections::default(),
            roots: roots
                .iter()
                .filter_map(|p| p.canonicalize().ok())
                .map(|path| super::strip_windows_extended_prefix(&path))
                .collect(),
            // Allow the newly read entry to compete for the shared limit.
            files: LruCache::new(NonZeroUsize::new(MAX_FILES + 1).unwrap()),
            sessions: LruCache::new(NonZeroUsize::new(MAX_FILES + 1).unwrap()),
        }
    }

    fn register(&mut self, view: View, now: Instant) {
        match view {
            View::File(path) => self.view(path, now),
            View::Session(session, inputs) => {
                if let Some(entry) = Session::new(inputs, now) {
                    // A late priming walk must not take a newer baseline than
                    // an already displayed page (including a database page).
                    for (path, stamp) in &entry.inputs.files {
                        let Some(stamp) = stamp else { continue };
                        let local = super::strip_windows_extended_prefix(path);
                        if self.roots.iter().any(|root| local.starts_with(root)) {
                            let key = super::file_signature_key(path);
                            if let Ok(mut versions) = watched_file_signatures().lock() {
                                versions.entry(key).or_insert(*stamp);
                            }
                        }
                    }
                    self.sessions.put(session, entry);
                    self.trim();
                }
            }
            View::Forget(prefix) => {
                let removed: Vec<_> = self
                    .sessions
                    .iter()
                    .filter(|(id, _)| id.starts_with(&prefix))
                    .map(|(id, _)| id.clone())
                    .collect();
                for key in removed {
                    self.sessions.pop(&key);
                }
            }
        }
    }

    // Prefer active windows, then the most recent reads. Reading another
    // page or preview must not silently displace an idle open session.
    fn trim(&mut self) {
        if self.files.len() + self.sessions.len() <= MAX_FILES {
            return;
        }
        let file = self
            .files
            .iter()
            .rev()
            .map(|(path, entry)| ((entry.selected(&self.selected), entry.viewed), path))
            .min_by_key(|(rank, _)| *rank);
        let session = self
            .sessions
            .iter()
            .rev()
            .map(|(key, entry)| ((self.selected.contains(key), entry.viewed), key))
            .min_by_key(|(rank, _)| *rank);
        if let Some((_, path)) =
            file.filter(|(rank, _)| session.is_none_or(|(other, _)| *rank <= other))
        {
            self.files.pop(&path.clone());
        } else if let Some((_, key)) = session {
            self.sessions.pop(&key.clone());
        }
    }

    fn check_sessions(
        &mut self,
        now: Instant,
        emit: &impl Fn(&DebouncedEvent),
        notify: impl Fn(&str),
    ) {
        let mut retired = Vec::new();
        for (session, entry) in &mut self.sessions {
            if (now.duration_since(entry.viewed) >= LIFETIME && !self.selected.contains(session))
                || entry.parents.iter().any(|(dir, id)| {
                    FileVersion::directory(dir).is_none_or(|current| current.id != *id)
                })
            {
                retired.push(session.clone());
                continue;
            }
            let mut routed = false;
            let changed = entry.inputs.changed(|path| {
                // Use the native signature even when Windows canonicalization
                // added a verbatim path prefix.
                let local = super::strip_windows_extended_prefix(path);
                if self.roots.iter().any(|root| local.starts_with(root))
                    && super::extract_provider_paths(&local).is_some()
                {
                    emit(&DebouncedEvent {
                        path: path.to_owned(),
                        kind: DebouncedEventKind::Any,
                    });
                    routed = true;
                }
            });
            if changed && !routed {
                notify(session);
            }
        }
        for session in retired {
            self.sessions.pop(&session);
        }
    }

    fn view(&mut self, key: PathBuf, now: Instant) {
        if let Some(entry) = self.files.get_mut(&key) {
            entry.viewed = now;
            entry.key = key;
            return;
        }
        let (Some(parent), Some(name)) = (key.parent(), key.file_name()) else {
            return;
        };
        if cfg!(windows) && super::is_network_path(&parent.to_string_lossy()) {
            return;
        }
        let Ok(parent) = parent.canonicalize() else {
            return;
        };
        let local = super::strip_windows_extended_prefix(&parent);
        if !self.roots.iter().any(|root| local.starts_with(root)) {
            return;
        }
        let path = parent.join(name);
        let Some(version) = FileVersion::at(&path) else {
            return;
        };
        let Some(directory) = directory_version(&parent) else {
            return;
        };
        // A page may be read before the OS watcher finishes registering.
        // Keep its first version so a later directory walk cannot hide an edit.
        let version = watched_file_signatures()
            .lock()
            .map_or(version, |mut signatures| {
                *signatures.entry(path.clone()).or_insert(version)
            });
        self.files.put(
            path,
            Entry {
                key,
                viewed: now,
                version: Some(version),
                directory,
            },
        );
        self.trim();
    }

    fn check(&mut self, now: Instant, emit: &impl Fn(&DebouncedEvent)) {
        let changed = |path| {
            emit(&DebouncedEvent {
                path,
                kind: DebouncedEventKind::Any,
            });
        };
        let mut retired = Vec::new();
        #[cfg(target_os = "macos")]
        let mut grown = Vec::new();
        for (path, entry) in &mut self.files {
            if now.duration_since(entry.viewed) >= LIFETIME && !entry.selected(&self.selected) {
                retired.push(path.clone());
                continue;
            }
            let Some(parent) = path.parent() else {
                continue;
            };
            let Some(dir) = directory_version(parent).filter(|dir| dir.id == entry.directory.id)
            else {
                // Retire a displaced directory. A fresh, validated page can
                // register it again without reviving the old file identity.
                retired.push(path.clone());
                continue;
            };
            let version = FileVersion::at(path);
            if version != entry.version {
                entry.version = version;
                // Deleted entries have no version. Defer to the native watcher
                // for removals, and report a recreation under the same name.
                if version.is_some() {
                    changed(path.clone());
                }
            }
            #[cfg(target_os = "macos")]
            if (dir.links > entry.directory.links || dir.bytes > entry.directory.bytes)
                && !grown.contains(&parent)
            {
                grown.push(parent);
            }
            entry.directory = dir;
        }
        #[cfg(target_os = "macos")]
        for dir in grown {
            // APFS reports directory entry growth through size/link count.
            // Replacing a metadata cache in place need not scan the folder.
            if dir.canonicalize().ok().as_deref() != Some(dir) {
                continue;
            }
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_none_or(|ext| ext != "jsonl")
                    || !entry.file_type().is_ok_and(|kind| kind.is_file())
                    || watched_file_signatures()
                        .lock()
                        .is_ok_and(|map| map.contains_key(&path))
                {
                    continue;
                }
                changed(path);
            }
        }
        for path in retired {
            self.files.pop(&path);
        }
    }
}

// Only APFS uses the additional membership hint. On other platforms rely
// on native discovery for new siblings and only stat known paths.
#[cfg(not(target_os = "macos"))]
type Directory = FileVersion;

#[cfg(not(target_os = "macos"))]
fn directory_version(path: &Path) -> Option<Directory> {
    FileVersion::directory(path)
}

#[cfg(target_os = "macos")]
struct Directory {
    id: (u64, u64),
    links: u64,
    bytes: u64,
}

#[cfg(target_os = "macos")]
fn directory_version(dir: &Path) -> Option<Directory> {
    let meta = fs::symlink_metadata(dir).ok()?;
    meta.is_dir().then(|| Directory {
        id: (meta.dev(), meta.ino()),
        links: meta.nlink(),
        bytes: meta.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::watcher::record_content_signature_change;
    use std::cell::RefCell;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    #[test]
    #[serial_test::serial]
    fn an_open_store_can_change_before_priming_and_late_notifications_deduplicate() {
        let _home = crate::test_utils::SandboxHome::new();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("tmp/key/chats");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("session-example.json");
        fs::write(&path, "before").unwrap();
        let mut recent = Recent::new(std::slice::from_ref(&root));
        let now = Instant::now();
        recent.register(
            View::Session("open".into(), LiveInputs::single_file(&path)),
            now,
        );
        fs::write(&path, "after").unwrap();
        crate::commands::watcher::prime_watch_signatures(&root);
        let seen = RefCell::new(Vec::new());
        let emit = |event: &DebouncedEvent| {
            if record_content_signature_change(&event.path) {
                seen.borrow_mut().push(event.path.clone());
            }
        };
        recent.check_sessions(now + INTERVAL, &emit, |_| panic!("unrouted change"));
        assert_eq!(seen.take().as_slice(), std::slice::from_ref(&path));
        assert!(!record_content_signature_change(&path));
        fs::write(&path, "another").unwrap();
        assert!(record_content_signature_change(&path));
        recent.check_sessions(now + INTERVAL, &emit, |_| panic!("duplicate"));
        assert_eq!(seen.take(), Vec::<PathBuf>::new());
    }

    #[test]
    fn forgotten_expired_and_displaced_stores_stop_notifying() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("data");
        fs::create_dir(&parent).unwrap();
        let path = parent.join("store.db");
        fs::write(&path, "first").unwrap();
        let mut recent = Recent::new(&[]);
        let now = Instant::now();
        let view = |name: &str| View::Session(name.to_owned(), LiveInputs::single_file(&path));
        recent.register(view("removed/session"), now);
        recent.register(view("closed"), now);
        recent.register(view("active"), now + INTERVAL);
        recent.register(View::Forget("removed/".into()), now + INTERVAL);
        assert_eq!(recent.sessions.len(), 2);
        fs::write(&path, "added").unwrap();
        let events = RefCell::new(Vec::new());
        recent.check_sessions(now + LIFETIME, &|_| panic!(), |id| {
            events.borrow_mut().push(id.to_owned());
        });
        assert_eq!(events.take(), ["active"]);
        recent.selected.set("window-3", Some("active".into()));
        fs::rename(&parent, tmp.path().join("previous")).unwrap();
        fs::create_dir(&parent).unwrap();
        fs::write(&path, "other store").unwrap();
        recent.check_sessions(now + LIFETIME, &|_| panic!(), |_| panic!("unrelated store"));
        assert!(recent.sessions.is_empty());
    }

    #[test]
    fn selected_sessions_survive_idle_time_across_windows_until_deselected() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let db = root.join("main.db");
        let log = root.join("a.jsonl");
        fs::write(&db, "before").unwrap();
        fs::write(&log, "before").unwrap();
        let now = Instant::now();
        let mut recent = Recent::new(std::slice::from_ref(&root));
        recent.register(
            View::Session("db".into(), LiveInputs::single_file(&db)),
            now,
        );
        recent.register(View::File(log.clone()), now);
        recent.selected.set("main", Some("db".into()));
        recent
            .selected
            .set("window-2", Some(log.to_string_lossy().into_owned()));
        recent.selected.set("window-3", Some("db".into()));
        recent.selected.set("main", None);

        let late = now + LIFETIME + INTERVAL;
        fs::write(&db, "changed db").unwrap();
        fs::write(&log, "changed log").unwrap();
        let events = RefCell::new(Vec::new());
        recent.check_sessions(late, &|_| panic!("unrouted"), |session| {
            events.borrow_mut().push(session.to_string());
        });
        recent.check(late, &|event| {
            events
                .borrow_mut()
                .push(event.path.to_string_lossy().into_owned());
        });
        assert_eq!(
            events.take(),
            ["db".to_owned(), log.to_string_lossy().into_owned()]
        );
        assert_eq!(recent.files.len(), 1);

        recent.selected.set("window-2", Some("unread".into()));
        recent.selected.set("window-3", None);
        recent.check_sessions(late + INTERVAL, &|_| panic!(), |_| panic!());
        recent.check(late + INTERVAL, &|_| panic!());
        assert!(recent.sessions.is_empty() && recent.files.is_empty());
    }

    #[test]
    fn selected_store_keeps_its_slot_without_growing_the_shared_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("store.db");
        fs::write(&db, "input").unwrap();
        let mut recent = Recent::new(&[]);
        let now = Instant::now();
        recent.selected.set("main", Some("db".into()));
        recent.register(
            View::Session("db".into(), LiveInputs::single_file(&db)),
            now,
        );
        for i in 0..2 * MAX_FILES {
            recent.register(
                View::Session(format!("preview-{i}"), LiveInputs::single_file(&db)),
                now + Duration::from_secs(i as u64 + 1),
            );
            assert!(recent.sessions.len() <= MAX_FILES);
        }
        assert_eq!(recent.sessions.len(), MAX_FILES);
        assert!(recent.sessions.contains("db"));
        assert!(recent
            .sessions
            .contains(&format!("preview-{}", MAX_FILES * 2 - 1)));
        recent.register(View::Forget("db".into()), now);
        assert!(!recent.sessions.contains("db"));
    }

    #[test]
    fn file_and_store_views_share_one_capacity() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().canonicalize().unwrap();
        let log = parent.join("chat.jsonl");
        let db = parent.join("store.db");
        fs::write(&log, "test").unwrap();
        fs::write(&db, "first").unwrap();
        let mut recent = Recent::new(&[parent]);
        let now = Instant::now();
        recent.register(View::File(log.clone()), now);
        for n in 0..MAX_FILES {
            recent.register(
                View::Session(n.to_string(), LiveInputs::single_file(&db)),
                now + INTERVAL,
            );
        }
        assert!(recent.files.is_empty());
        recent.register(View::File(log), now + 2 * INTERVAL);
        assert_eq!(recent.sessions.len() + recent.files.len(), MAX_FILES);
        assert!(!recent.sessions.contains("0"));
    }

    #[test]
    #[serial_test::serial]
    fn a_page_opened_during_registration_keeps_its_version() {
        let _home = crate::test_utils::SandboxHome::new();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("projects");
        let dir = root.join("example");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let mut recent = Recent::new(std::slice::from_ref(&root));
        let now = Instant::now();
        fs::write(&path, b"one\n").unwrap();
        recent.view(path.clone(), now);
        fs::write(&path, b"one\ntwo\n").unwrap();
        // The OS can take seconds to start the stream. A late baseline
        // must not consume a change the open transcript has yet to see.
        crate::commands::watcher::prime_watch_signatures(&root);
        let seen = RefCell::new(Vec::new());
        recent.check(now + INTERVAL, &|event| {
            if record_content_signature_change(&event.path) {
                seen.borrow_mut().push(event.path.clone());
            }
        });
        assert_eq!(seen.take().as_slice(), std::slice::from_ref(&path));
        assert!(!record_content_signature_change(&path));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn recovers_missing_edits_and_siblings_without_replaying_late_events() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let first = root.join("first.jsonl");
        let other = root.join("known.jsonl");
        let added = root.join("added.jsonl");
        let mut recent = Recent::new(std::slice::from_ref(&root));
        let now = Instant::now();

        for path in [&first, &other] {
            fs::write(path, b"one\n").unwrap();
            assert!(record_content_signature_change(path));
            recent.view(path.clone(), now);
        }
        let seen = RefCell::new(Vec::new());
        let emit = |event: &DebouncedEvent| {
            if record_content_signature_change(&event.path) {
                seen.borrow_mut().push(event.path.clone());
            }
        };
        recent.check(now, &emit);
        assert!(seen.borrow().is_empty());
        fs::write(&first, b"one\ntwo\n").unwrap();
        fs::write(&added, b"three\n").unwrap();
        symlink(&added, root.join("link.jsonl")).unwrap();
        fs::write(root.join(".session_cache.json"), b"{}").unwrap();

        recent.check(now, &emit);
        assert_eq!(seen.take(), vec![first.clone(), added.clone()]);
        // A delayed native notification for either change must be a no-op.
        assert!(!record_content_signature_change(&first));
        assert!(!record_content_signature_change(&added));
        fs::write(&other, b"already delivered\n").unwrap();
        assert!(record_content_signature_change(&other));
        recent.check(now, &emit);
        assert!(seen.borrow().is_empty());
        // Ordinary appends do not need a directory walk.
        fs::write(&first, b"one\ntwo\nthree\n").unwrap();
        recent.check(now, &emit);
        assert_eq!(seen.take(), vec![first]);
    }

    #[cfg(unix)]
    #[test]
    fn only_recent_pages_beneath_registered_roots_are_checked() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().canonicalize().unwrap();
        let root = parent.join("projects");
        fs::create_dir(&root).unwrap();
        let outside = parent.join("outside.jsonl");
        fs::write(&outside, b"outside").unwrap();
        let link = root.join("link.jsonl");
        symlink(&outside, &link).unwrap();
        let mut recent = Recent::new(std::slice::from_ref(&root));
        let now = Instant::now();
        recent.view(outside, now);
        recent.view(link, now);
        assert!(recent.files.is_empty());
        for i in 0..=MAX_FILES {
            let path = root.join(format!("{i}.jsonl"));
            fs::write(&path, b"log").unwrap();
            assert!(record_content_signature_change(&path));
            recent.view(path, now);
        }
        assert_eq!(recent.files.len(), MAX_FILES);
        assert!(!recent.files.contains(&root.join("0.jsonl")));
        recent.view(root.join("1.jsonl"), now + INTERVAL);
        recent.check(now + LIFETIME, &|_| panic!("stale event"));
        assert_eq!(recent.files.len(), 1);
        recent.check(now + LIFETIME + INTERVAL, &|_| panic!("expired event"));
        assert!(recent.files.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn changing_an_ancestor_does_not_expose_another_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let parent = root.join("projects");
        let path = parent.join("project/viewed.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"log").unwrap();
        let mut recent = Recent::new(std::slice::from_ref(&parent));
        recent.view(path, Instant::now());

        fs::rename(&parent, root.join("old")).unwrap();
        fs::create_dir_all(root.join("other/project")).unwrap();
        fs::write(root.join("other/project/viewed.jsonl"), b"other").unwrap();
        fs::write(root.join("other/project/another.jsonl"), b"other").unwrap();
        symlink(root.join("other"), &parent).unwrap();
        recent.check(Instant::now(), &|_| panic!("event outside original parent"));
        assert!(recent.files.is_empty());
        fs::remove_file(&parent).unwrap();
        fs::rename(root.join("old"), &parent).unwrap();
        recent.view(parent.join("project/viewed.jsonl"), Instant::now());
        assert_eq!(recent.files.len(), 1);
    }
}
