//! Global statistics for versioned provider sessions. Keep one date range
//! per source and share the memory budget across providers. Cache only
//! aggregate numbers and their labels, never the transcript or prompt.

use super::{
    build_global_session_file_stats_from_messages, is_conversation_message_type,
    load_stats_messages, load_stats_session_messages,
    session_files::{regular_subagent_files, FileVersion, HistorySnapshot},
    stats_provider_id, SessionFileStats, SessionTree, StatsMode, StatsProvider,
};
use crate::commands::session::index_cache::{BuildLocks, IndexCache};
use crate::models::{ClaudeMessage, ClaudeSession};
use crate::providers::{
    antigravity_cli, codex, message_source::Version, openinterpreter, qoder,
    scan_report::ScanReport, vibe,
};
use chrono::{DateTime, Utc};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

const BUDGET: usize = 32 * 1024 * 1024;
type Range = (Option<DateTime<Utc>>, Option<DateTime<Utc>>);
// Keep the exact URI for virtual sessions. Path equality would collapse
// repeated separators. Rollout file names need not be valid UTF-8.
type Key = (StatsProvider, OsString);
type Cache = IndexCache<Key, Arc<Entry>>;
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(Cache::new(8192, BUDGET)));
static ROLLOUT_READERS: BuildLocks = BuildLocks::new();
static PROVIDER_READERS: BuildLocks = BuildLocks::new();

enum Source {
    Rollout(FileVersion),
    Session(Version),
}

struct Entry {
    source: Source,
    range: Range,
    totals: Totals,
}

impl Entry {
    fn get(key: &Key, range: Range) -> Option<Arc<Self>> {
        CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .filter(|entry| entry.range == range)
            .cloned()
    }

    fn save(self, key: Key) {
        let weight = key.1.capacity()
            + size_of::<Key>()
            + size_of::<Self>()
            + self.totals.heap_bytes()
            + match &self.source {
                Source::Session(version) => version.bytes(),
                Source::Rollout(_) => 0,
            };
        CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .put(key, Arc::new(self), weight);
    }
}

struct Totals {
    billing: SessionFileStats,
    // Most logs have only conversation turns. Store a second aggregate
    // only if the two modes can disagree, e.g. a compaction boundary.
    conversation: Option<Box<SessionFileStats>>,
}

impl Totals {
    fn from_messages(
        provider: StatsProvider,
        project_name: &str,
        project_path: &str,
        messages: &[ClaudeMessage],
        range: Range,
    ) -> Option<Self> {
        let aggregate = |mode| {
            build_global_session_file_stats_from_messages(
                provider,
                project_name.to_owned(),
                project_path.to_owned(),
                messages,
                mode,
                range.0.as_ref(),
                range.1.as_ref(),
            )
        };
        let billing = aggregate(StatsMode::BillingTotal)?;
        let conversation = if messages.iter().all(|m| {
            is_conversation_message_type(&m.message_type) && !m.is_sidechain.unwrap_or(false)
        }) {
            None
        } else {
            Some(Box::new(aggregate(StatsMode::ConversationOnly)?))
        };
        Some(Self {
            billing,
            conversation,
        })
    }

    fn select(&self, mode: StatsMode) -> SessionFileStats {
        match mode {
            StatsMode::BillingTotal => &self.billing,
            StatsMode::ConversationOnly => self.conversation.as_deref().unwrap_or(&self.billing),
        }
        .clone()
    }

    fn heap_bytes(&self) -> usize {
        self.billing.aggregate_heap_bytes()
            + self.conversation.as_deref().map_or(0, |other| {
                size_of::<SessionFileStats>() + other.aggregate_heap_bytes()
            })
    }
}

impl SessionFileStats {
    fn aggregate_heap_bytes(&self) -> usize {
        // Include sparse buckets, control bytes, and heap-backed strings.
        fn buckets<K, V>(map: &HashMap<K, V>) -> usize {
            map.capacity() * (size_of::<(K, V)>() + 1) * 2
        }
        fn named<V>(map: &HashMap<String, V>) -> usize {
            buckets(map) + map.keys().map(String::capacity).sum::<usize>()
        }
        self.project_name.capacity()
            + self.project_path.capacity()
            + named(&self.tool_usage)
            + named(&self.skill_usage)
            + named(&self.subagent_usage)
            + named(&self.daily_stats)
            + self
                .daily_stats
                .values()
                .map(|d| d.date.capacity())
                .sum::<usize>()
            + buckets(&self.activity_data)
            + named(&self.model_usage)
            + named(&self.model_costs)
            + named(&self.model_context_usage)
            + self
                .model_context_usage
                .values()
                .map(|rows| {
                    buckets(rows)
                        + rows
                            .values()
                            .filter_map(|row| row.rates_until.as_ref())
                            .map(String::capacity)
                            .sum::<usize>()
                })
                .sum::<usize>()
    }
}

fn calculate(provider: StatsProvider, source: &HistorySnapshot, range: Range) -> Option<Totals> {
    let (cwd, mut messages) = codex::parse_rollout_stats(source).ok()?;
    if messages.is_empty() {
        return None;
    }
    let cwd = cwd.as_deref().unwrap_or("unknown");
    if provider == StatsProvider::OpenInterpreter {
        for message in &mut messages {
            message.provider = Some("openinterpreter".into());
        }
    }
    let tag = stats_provider_id(provider);
    let folder = Path::new(cwd)
        .file_name()
        .map_or_else(|| cwd.into(), |name| name.to_string_lossy());
    Totals::from_messages(
        provider,
        &format!("{folder} [{tag}]"),
        &format!("{tag}://{cwd}"),
        &messages,
        range,
    )
}

fn load_rollout(
    provider: StatsProvider,
    root: &Path,
    path: &Path,
    mode: StatsMode,
    range: Range,
) -> Option<SessionFileStats> {
    let key = (provider, path.as_os_str().to_owned());
    // Coalesce the two concurrent dashboard requests before decoding. This
    // lock is striped by file, separate from the short cache operations.
    let _reading = ROLLOUT_READERS.acquire(path);
    for retry in [false, true] {
        let source = HistorySnapshot::open_in(path.to_owned(), root, retry).ok()?;
        if let Some(version) = source.version {
            if let Some(entry) = Entry::get(&key, range) {
                if matches!(entry.source, Source::Rollout(old) if old == version) {
                    return Some(entry.totals.select(mode));
                }
            }
        }
        let totals = calculate(provider, &source, range);
        let stable = source.unchanged();
        if !stable && (!retry || !source.readable()) {
            continue;
        }
        let totals = totals?;
        let answer = totals.select(mode);
        if let Some(version) = source.version.filter(|_| stable) {
            Entry {
                source: Source::Rollout(version),
                range,
                totals,
            }
            .save(key);
        }
        return Some(answer);
    }
    None
}

pub(super) fn collect_rollouts(
    provider: StatsProvider,
    mode: StatsMode,
    start: Option<&DateTime<Utc>>,
    end: Option<&DateTime<Utc>>,
) -> (Vec<SessionFileStats>, HashSet<String>) {
    let report = ScanReport::default();
    let roots: Vec<PathBuf> = match provider {
        StatsProvider::Codex => codex::stats_roots(),
        StatsProvider::OpenInterpreter => openinterpreter::session_dirs(&report)
            .into_iter()
            .filter_map(|dir| dir.canonicalize().ok())
            .collect(),
        _ => unreachable!("only rollout providers"),
    };

    // One walk of each provider root, even with many projects. Both
    // providers use identical rollout names and compression precedence.
    let range = (start.copied(), end.copied());
    let rows: Vec<_> = roots
        .par_iter()
        .flat_map(|root| {
            codex::discover_rollouts(std::slice::from_ref(root), &report)
                .into_par_iter()
                .filter_map(move |path| load_rollout(provider, root, &path, mode, range))
        })
        .collect();
    let tag = stats_provider_id(provider);
    let projects = rows
        .iter()
        .map(|row| format!("{tag}:{}", row.project_path))
        .collect();
    (rows, projects)
}

pub(super) fn collect_antigravity_cli(
    mode: StatsMode,
    range: Range,
    projects: &mut HashSet<String>,
) -> Vec<SessionFileStats> {
    let provider = StatsProvider::Antigravity;
    let _reader = read_provider(provider);
    let sessions = antigravity_cli::stats_sessions();
    projects.extend(sessions.iter().map(|(key, _)| format!("antigravity:{key}")));
    sessions
        .par_iter()
        .filter_map(|(key, session)| {
            session_stats(
                provider,
                mode,
                range,
                &format!("{} [antigravity]", session.project_name),
                key,
                session,
                None,
            )
        })
        .collect()
}

/// Coalesce the two simultaneous dashboard modes. Some readers use Rayon
/// themselves. Only wait on the calling thread, before scheduling parallel
/// work, so a worker can never be waiting for a task it suspended.
pub(super) fn read_provider(provider: StatsProvider) -> Option<std::sync::MutexGuard<'static, ()>> {
    rayon::current_thread_index()
        .is_none()
        .then(|| PROVIDER_READERS.acquire(Path::new(stats_provider_id(provider))))
}

pub(super) fn session_stats(
    provider: StatsProvider,
    mode: StatsMode,
    range: Range,
    project_name: &str,
    project_path: &str,
    session: &ClaudeSession,
    tree: Option<&SessionTree>,
) -> Option<SessionFileStats> {
    let tag = stats_provider_id(provider);
    let path = &session.file_path;
    let aggregate = |messages: &[ClaudeMessage]| {
        build_global_session_file_stats_from_messages(
            provider,
            project_name.to_owned(),
            project_path.to_owned(),
            messages,
            mode,
            range.0.as_ref(),
            range.1.as_ref(),
        )
    };
    // A parent version alone cannot validate other transcripts. Recheck
    // membership before every lookup and don't retain a partial rollup.
    if tree.is_some_and(|t| t.is_subagent_run(&session.actual_session_id)) {
        return None;
    }
    if tree.is_some_and(|t| t.has_children(&session.actual_session_id))
        || (provider == StatsProvider::Qoder && !regular_subagent_files(Path::new(path)).is_empty())
    {
        return aggregate(&load_stats_session_messages(provider, tree, session, mode).ok()??);
    }

    let key = (provider, OsString::from(path));
    if let Some(entry) = Entry::get(&key, range) {
        let stats = &entry.totals.billing;
        if stats.project_name == project_name
            && stats.project_path == project_path
            && matches!(&entry.source, Source::Session(version) if version.is_current(tag, path))
        {
            return Some(entry.totals.select(mode));
        }
    }

    let version = Version::resolve(tag, path);
    let (messages, reusable) = match provider {
        // The cached Qoder value is always the parent alone. If a subagent
        // appears mid-read, the membership check above bypasses it next time.
        StatsProvider::Qoder => (qoder::load_messages(path).ok()?, true),
        StatsProvider::Vibe => vibe::load_for_window(path).ok()?,
        _ if version.as_ref().is_some_and(Version::has_tree) => {
            match version.as_ref()?.read_tree(tag, path) {
                Some(rows) => (rows, true),
                None => (load_stats_messages(provider, path).ok()?, false),
            }
        }
        _ => (load_stats_messages(provider, path).ok()?, true),
    };
    let Some(version) =
        version.filter(|v| reusable && v.bytes() < BUDGET && v.is_current(tag, path))
    else {
        return aggregate(&messages);
    };
    let totals = Totals::from_messages(provider, project_name, project_path, &messages, range)?;
    let answer = totals.select(mode);
    Entry {
        source: Source::Session(version),
        range,
        totals,
    }
    .save(key);
    Some(answer)
}
