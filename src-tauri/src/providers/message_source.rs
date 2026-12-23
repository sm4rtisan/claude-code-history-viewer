//! Inputs to a provider's transcript, resolved again on every reuse.
//! An absent optional file is also an input (e.g. a new WAL or sidecar).
//! Unverifiable layouts still use the provider's normal, uncached reader.

use super::{
    aider, amazon_q, antigravity_cli, claude_ai, cline, codebuddy, continue_dev, copilot,
    copilot_cli, crush, cursor, cursor_acp, cursor_agent, forgecode, gemini, goose, grok, hermes,
    kilo, kimi, kimi_code, kiro, kiro_files, llm, ompi, opencode, pearai, pi, qoder, qwen, trae,
    vibe, vscode, zcode, zed,
};
use crate::commands::stats::session_files::{FileVersion, RecordFolder};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Version {
    files: Vec<(PathBuf, Option<FileVersion>)>,
    tree: Option<FileTree>,
}

#[derive(Debug, PartialEq, Eq)]
struct FileTree {
    layout: Layout,
    first_directory: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Layout {
    OpenCode { part_ends: Vec<usize> },
    OpenHands,
}

/// Only the inputs needed to notice a new message. No open handles or
/// per-event file lists survive the page request.
pub(crate) struct LiveInputs {
    pub(crate) files: Vec<(PathBuf, Option<FileVersion>)>,
    directory: bool,
}

impl LiveInputs {
    #[cfg(test)]
    pub(crate) fn single_file(path: &Path) -> Self {
        Version::file(path).unwrap().live_inputs().unwrap()
    }

    pub(crate) fn changed(&mut self, mut visit: impl FnMut(&Path)) -> bool {
        let mut changed = false;
        for (path, stamp) in &mut self.files {
            let next = if self.directory {
                FileVersion::directory(path)
            } else {
                FileVersion::at(path)
            };
            if *stamp != next {
                *stamp = next;
                changed = true;
                visit(path);
            }
        }
        changed
    }
}

impl Version {
    pub(crate) fn live_inputs(&self) -> Option<LiveInputs> {
        let inputs = match &self.tree {
            // The first directory holds OpenHands events or OpenCode messages.
            // Its stamp tracks additions. It cannot validate old records for
            // cache reuse, for which is_current still checks every input.
            Some(tree) => std::slice::from_ref(self.files.get(tree.first_directory)?),
            // Grok's transcript, summary, signals, updates and events fit.
            // Do not subscribe to each chunk of an unbounded manifest.
            None if self.files.len() <= 5 => &self.files,
            None => return None,
        };
        Some(LiveInputs {
            files: inputs.to_vec(),
            directory: self.tree.is_some(),
        })
    }

    fn new(files: Vec<(PathBuf, Option<FileVersion>)>) -> Self {
        Self { files, tree: None }
    }

    pub(super) fn tree(
        paths: Vec<PathBuf>,
        layout: Layout,
        directories: Vec<(PathBuf, FileVersion)>,
    ) -> Option<Self> {
        let mut version = Self::files(paths)?;
        version.tree = Some(FileTree {
            layout,
            first_directory: version.files.len(),
        });
        version.files.extend(
            directories
                .into_iter()
                .map(|(dir, stamp)| (dir, Some(stamp))),
        );
        Some(version)
    }

    /// Check file contents via their versions, and directory membership via
    /// the directories' own versions. Avoid thousands of repeated `read_dir`
    /// calls for legacy `OpenCode` logs while still catching edited old parts.
    pub(crate) fn is_current(&self, provider: &str, session: &str) -> bool {
        use rayon::prelude::*;
        let Some(tree) = &self.tree else {
            return Self::resolve_with(provider, session, Self::database).as_ref() == Some(self);
        };
        let root = match &tree.layout {
            Layout::OpenCode { .. } => {
                let Some((storage, db, id)) = opencode_paths(provider, session) else {
                    return false;
                };
                if !matches!(db.try_exists(), Ok(false)) {
                    return false;
                }
                storage.join("message").join(id)
            }
            Layout::OpenHands => {
                let Some(dir) = super::openhands::event_directory(session) else {
                    return false;
                };
                dir
            }
        };
        let (files, dirs) = self.files.split_at(tree.first_directory);
        if dirs.first().is_none_or(|(path, _)| *path != root) {
            return false;
        }
        if matches!(tree.layout, Layout::OpenHands) {
            let Ok(folder) = RecordFolder::open(&root) else {
                return false;
            };
            // All events share one directory. More than two readers
            // contend on that directory without improving latency much.
            return files
                .par_chunks(files.len().div_ceil(2).max(32))
                .all(|chunk| {
                    chunk.iter().all(|(path, old)| {
                        old.is_some_and(|stamp| folder.contains_version(path, stamp))
                    })
                })
                && FileVersion::directory(&root) == dirs[0].1;
        }
        dirs.par_iter()
            .with_min_len(32)
            .all(|(path, old)| FileVersion::directory(path) == *old)
            && files
                .par_iter()
                .with_min_len(32)
                .all(|(path, old)| FileVersion::at(path) == *old)
    }

    /// Reuse the sorted file list that we just validated. Return None on
    /// malformed or unexpected input so the tolerant reader can recover it.
    pub(crate) fn read_tree(
        &self,
        provider: &str,
        session: &str,
    ) -> Option<Vec<crate::models::ClaudeMessage>> {
        use rayon::prelude::*;
        let tree = self.tree.as_ref()?;
        let Layout::OpenCode { part_ends: ends } = &tree.layout else {
            let files = self.files[..tree.first_directory]
                .par_iter()
                .map(|(path, stamp)| (path.as_path(), *stamp));
            let (rows, complete) =
                super::openhands::read_events(session, &self.files[tree.first_directory].0, files);
            return complete.then_some(rows);
        };
        let uri = if provider == "kilo" {
            kilo::to_store_scheme(session)
        } else {
            session.to_owned()
        };
        let (_, id) = opencode::parse_session_path(&uri)?;
        let folder = RecordFolder::open(&self.files[tree.first_directory].0).ok()?;
        ends.par_iter()
            .enumerate()
            .with_min_len(16)
            .map(|(index, &end)| {
                let start = if index == 0 {
                    ends.len()
                } else {
                    ends[index - 1]
                };
                let (file, stamp) = &self.files[index];
                let bytes = folder.read_versioned(file, *stamp).ok()?;
                opencode::read_listed_message(provider, &id, file, &bytes, &self.files[start..end])
            })
            .collect()
    }

    pub(crate) fn has_tree(&self) -> bool {
        self.tree.is_some()
    }

    pub fn bytes(&self) -> usize {
        self.tree.as_ref().map_or(0, |tree| match &tree.layout {
            Layout::OpenCode { part_ends } => part_ends.capacity() * size_of::<usize>(),
            Layout::OpenHands => 0,
        }) + self.files.capacity() * size_of::<(PathBuf, Option<FileVersion>)>()
            + self
                .files
                .iter()
                .map(|(path, _)| path.capacity())
                .sum::<usize>()
    }

    pub(super) fn file(path: impl Into<PathBuf>) -> Option<Self> {
        let path = path.into();
        let stamp = FileVersion::at(&path)?;
        Some(Self::new(vec![(path, Some(stamp))]))
    }

    /// For providers that open with containment checks before the cache
    /// lookup. A replacement must never label bytes from the old handle.
    pub(super) fn matching(path: &Path, opened: Option<FileVersion>) -> Option<Self> {
        let stamp = opened?;
        (FileVersion::at(path)? == stamp).then(|| Self::new(vec![(path.to_owned(), Some(stamp))]))
    }

    /// A permission change affects Unix ctime. Only a last-known sidebar
    /// label can use this weaker check, never a readable file or its rows.
    pub(super) fn same_file_and_sidecars(&self, current: &Self) -> bool {
        let (Some((path, Some(old))), Some((now_path, Some(now)))) =
            (self.files.first(), current.files.first())
        else {
            return false;
        };
        path == now_path
            && old.id == now.id
            && old.len == now.len
            && old.modified == now.modified
            && self.files[1..] == current.files[1..]
    }

    pub(super) fn optional(mut self, path: PathBuf) -> Option<Self> {
        let state = match fs::symlink_metadata(&path) {
            Ok(meta) => Some(FileVersion::from_metadata(&path, &meta)?),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(_) => return None,
        };
        self.files.push((path, state));
        Some(self)
    }

    // Directory mtime alone misses edits to the contents of an old event.
    pub(super) fn files(paths: Vec<PathBuf>) -> Option<Self> {
        use rayon::prelude::*;
        paths
            .into_par_iter()
            .with_min_len(32)
            .map(|path| {
                let stamp = FileVersion::at(&path)?;
                Some((path, Some(stamp)))
            })
            .collect::<Option<Vec<_>>>()
            .map(Self::new)
    }

    // Never open and close a SQLite database outside SQLite just to
    // fingerprint it: on Unix doing so can release process-wide locks.
    pub(super) fn database(path: PathBuf) -> Option<Self> {
        let inputs = Self::database_inputs(path)?;
        // On Windows last-write timestamps can be deferred while SQLite
        // holds the WAL open. A change is useful for refresh, but an equal
        // stamp is insufficient proof for reusing cached messages or titles.
        if cfg!(windows) && inputs.files.get(1)?.1.is_some() {
            return None;
        }
        Some(inputs)
    }

    fn database_inputs(path: PathBuf) -> Option<Self> {
        let sidecar = |suffix: &str| {
            let mut name = path.as_os_str().to_os_string();
            name.push(suffix);
            PathBuf::from(name)
        };
        let wal = sidecar("-wal");
        if sidecar("-journal").try_exists().ok()? {
            return None;
        }
        Self::file(path)?.optional(wal)
    }

    /// Capture both files on a page read, including for a non-cacheable
    /// database. A separate version check authorizes insertion and reuse.
    pub fn resolve(provider: &str, session: &str) -> Option<Self> {
        Self::resolve_with(provider, session, Self::database_inputs)
    }

    fn resolve_with(
        provider: &str,
        session: &str,
        database: fn(PathBuf) -> Option<Self>,
    ) -> Option<Self> {
        let path = Path::new(session);
        match provider {
            "pi" => pi::validate_under_root(&pi::PI_STORE, path).ok()?,
            "ompi" => pi::validate_under_root(&ompi::OMPI_STORE, path).ok()?,
            "continue" => continue_dev::validate_under_base(&continue_dev::CONTINUE, path).ok()?,
            "pearai" => continue_dev::validate_under_base(&pearai::PEARAI, path).ok()?,
            "cursor-agent" => cursor_agent::validate_under_base(path).ok()?,
            "qwen" => qwen::validate_under_base(path).ok()?,
            "codebuddy" => codebuddy::validate_session_path(path).ok()?,
            "qoder" => {
                // Match the provider's opened-file containment and link checks.
                qoder::check_transcript(path)?;
            }
            "gemini" => return Self::file(gemini::validate_session_path(session).ok()?),
            "copilot" if copilot::is_vscode_session_path(session) => {
                return Self::file(vscode::validate_session_path(session).ok()?);
            }
            "copilot" => return copilot_cli::message_source(session),
            "aider" => {
                let (history, _) = aider::parse_session_path(session).ok()?;
                let history = Path::new(history);
                aider::validate_history_file(history).ok()?;
                return Self::file(history);
            }
            "antigravity" if antigravity_cli::owns_session_path(session) => {
                return antigravity_cli::message_source(session);
            }
            "antigravity" => return Self::file(super::antigravity::direct_transcript(session)?),
            "claude-ai" => return claude_ai::message_source(session),
            "cline" => return cline::message_source(session),
            "grok" => return grok::message_source(session),
            "kimi" if kimi_code::owns_session_path(session) => {
                return kimi_code::message_source(session)
            }
            "kimi" => return kimi::message_source(session),
            "vibe" => return vibe::message_source(session),
            "openhands" => return super::openhands::message_source(session),
            "kiro" => {
                let tail = session.strip_prefix("kiro://").unwrap_or(session);
                return if kiro_files::is_locator(tail) {
                    kiro_files::message_source(tail)
                } else {
                    database(kiro::get_db_path()?)
                };
            }
            "amazonq" => return database(amazon_q::get_db_path()?),
            "goose" => return database(goose::get_db_path()?),
            "llm" => return database(llm::get_db_path()?),
            "zed" => return database(zed::get_db_path()?),
            "zcode" => return database(zcode::db_path()?),
            "cursor" => {
                return database(cursor::get_base_path()?.join("globalStorage/state.vscdb"))
            }
            "cursor-acp" => return database(cursor_acp::message_db(session).ok()?),
            "forgecode" => {
                return database(Path::new(&forgecode::get_base_path()?).join(".forge.db"))
            }
            "hermes" => return database(hermes::message_location(session).ok()?.0),
            "crush" => {
                let (dir, _) = crush::parse_session_path(session).ok()?;
                return database(crush::db_path_for(&dir).ok()?);
            }
            "trae" => {
                let (key, _) = trae::parse_session_path(session).ok()?;
                return database(trae::workspace_db(&key)?.1);
            }
            "opencode" | "kilo" => {
                let (storage, db, id) = opencode_paths(provider, session)?;
                if storage.join("message").join(&id).try_exists().ok()? {
                    // Mixed installations may fall back to JSON after a SQL
                    // read error. Avoid persisting an ambiguous result.
                    if db.try_exists().ok()? {
                        return None;
                    }
                    return opencode::legacy_message_source(&storage, &id);
                }
                return database(db);
            }
            _ => return None,
        }
        Self::file(path)
    }
}

fn opencode_paths(provider: &str, session: &str) -> Option<(PathBuf, PathBuf, String)> {
    let (base, db, uri) = if provider == "kilo" {
        (
            kilo::get_base_path()?,
            kilo::db_file(),
            kilo::to_store_scheme(session),
        )
    } else {
        (
            opencode::get_base_path()?,
            opencode::OPENCODE_DB_FILE.to_owned(),
            session.to_owned(),
        )
    };
    let (_, id) = opencode::parse_session_path(&uri)?;
    let base = Path::new(&base);
    let storage = base.join("storage");
    let db = base.join(db);
    Some((storage, db, id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn five_inputs_can_include_grok_sidecars_without_polling_an_entire_log() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("chat_history.jsonl");
        std::fs::write(&main, "{}").unwrap();
        let mut source = Version::file(main).unwrap();
        for name in [
            "summary.json",
            "signals.json",
            "updates.jsonl",
            "events.jsonl",
        ] {
            source = source.optional(dir.path().join(name)).unwrap();
        }
        let mut tracked = source
            .live_inputs()
            .expect("the main log and its four sidecars");
        assert!(!tracked.changed(|_| {}));
        std::fs::write(dir.path().join("events.jsonl"), "{}").unwrap();
        assert!(tracked.changed(|_| {}));
        assert!(!tracked.changed(|_| {}));
    }

    #[test]
    fn live_inputs_cover_a_wal_and_the_events_directory_without_copying_a_tree() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("data.db");
        std::fs::write(&file, "data").unwrap();
        let mut db = Version::database(file.clone())
            .unwrap()
            .live_inputs()
            .unwrap();
        assert!(!db.changed(|_| {}));
        let wal = dir.path().join("data.db-wal");
        std::fs::write(&wal, "commit").unwrap();
        assert!(db.changed(|_| {}));
        assert!(!db.changed(|_| {}));
        std::fs::remove_file(wal).unwrap();
        assert!(db.changed(|_| {}));

        let folder = dir.path().to_owned();
        let stamp = FileVersion::directory(&folder).unwrap();
        let mut events = Version::tree(
            vec![file.clone(); 100],
            super::Layout::OpenHands,
            vec![(folder.clone(), stamp)],
        )
        .unwrap()
        .live_inputs()
        .unwrap();
        assert_eq!(events.files.len(), 1);
        assert!(!events.changed(|_| {}));
        std::fs::write(folder.join("101.json"), b"{}").unwrap();
        assert!(events.changed(|_| {}));
        assert!(!events.changed(|_| {}));
        let huge = Version::files(vec![file; 500]).unwrap();
        assert!(huge.live_inputs().is_none());
    }

    #[test]
    fn a_replaced_path_cannot_publish_a_summary_from_the_prior_handle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events");
        fs::write(&path, "one").unwrap();
        let file = fs::File::open(&path).unwrap();
        let opened = FileVersion::current(&file);
        assert!(Version::matching(&path, opened).is_some());
        let second = dir.path().join("replacement");
        fs::write(&second, "two").unwrap();
        fs::rename(second, &path).unwrap();
        assert!(Version::matching(&path, opened).is_none());
        assert!(Version::matching(&path, None).is_none());
    }

    #[test]
    fn database_version_tracks_both_creation_and_commits_in_an_uncheckpointed_wal() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        let before = Version::database(db.clone());
        conn.execute_batch("CREATE TABLE states (value TEXT);")
            .unwrap();
        let first = Version::database(db.clone());
        let main = FileVersion::at(&db);
        conn.execute_batch("INSERT INTO states VALUES ('more');")
            .unwrap();
        assert_eq!(FileVersion::at(&db), main);
        let inputs = Version::database_inputs(db.clone()).unwrap();
        let live = inputs.live_inputs().unwrap();
        assert_eq!(live.files.len(), 2);
        assert!(live.files.iter().all(|(_, stamp)| stamp.is_some()));
        let second = Version::database(db);
        if cfg!(windows) {
            assert!(first.is_none() && second.is_none());
        } else {
            assert!(first.is_some() && second.is_some());
            assert_ne!(before, first);
            assert_ne!(first, second);
        }
    }
}
