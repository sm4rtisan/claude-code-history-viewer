pub(crate) mod window;

use crate::commands::session::SearchFilters;
use crate::models::{ClaudeMessage, ClaudeProject, ClaudeSession, MessagePage};
use crate::providers::{
    self,
    opencode::{
        sidebar::{self, ListedProject, ListedSession},
        OPENCODE_DB_FILE,
    },
};
use crate::utils::{parse_rfc3339_utc, search_result_priority};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// Parameter for passing custom Claude paths from frontend
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomClaudePathParam {
    pub path: String,
    pub label: Option<String>,
}

// Only these providers have WSL-specific loaders that accept UNC-backed paths.
// Other providers remain native-only even when WSL search is enabled.
const WSL_SEARCHABLE_PROVIDER_IDS: &[&str] = &["claude", "copilot"];

fn is_wsl_search_provider(provider: &str) -> bool {
    WSL_SEARCHABLE_PROVIDER_IDS.contains(&provider)
}

/// Keep native provider selection separate from WSL provider routing.
///
/// The optional request list is used by newer clients to make the source split
/// explicit. Older clients can omit it; in that case we derive the safe WSL
/// subset from the native provider selection. In both cases, the backend
/// validates the provider capability and active-provider membership.
fn select_wsl_search_providers(
    native_providers: &[String],
    requested_wsl_providers: Option<&[String]>,
) -> Vec<String> {
    let requested = requested_wsl_providers.unwrap_or(native_providers);

    requested
        .iter()
        .filter(|provider| native_providers.iter().any(|native| native == *provider))
        .filter(|provider| is_wsl_search_provider(provider.as_str()))
        .cloned()
        .collect()
}

/// Derive each priority and instant once. Equal instants retain provider
/// and file order even when the original offsets differ. Only two invalid
/// timestamps use the descending raw-string tie-breaker.
fn rank_global_results(messages: &mut [ClaudeMessage], query_lower: &str) {
    use std::cmp::Reverse;
    messages.sort_by_cached_key(|message| {
        let when = parse_rfc3339_utc(&message.timestamp);
        (
            search_result_priority(message, query_lower),
            Reverse(when),
            Reverse(when.is_none().then(|| message.timestamp.clone())),
        )
    });
}

/// Detect all available providers
#[tauri::command]
pub async fn detect_providers() -> Result<Vec<providers::ProviderInfo>, String> {
    Ok(providers::detect_providers())
}

// Desktop windows submit one request per provider. Share the limit across
// requests so a burst of large exports and database reads cannot each get a
// separate pool. Leave the async runtime free while a slot is pending.
static PROJECT_SCANS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(6);
const SCAN_QUEUE_BUDGET: std::time::Duration = std::time::Duration::from_millis(250);

// Only smooth the initial burst. If all slots are waiting on busy databases,
// let the other providers through after one shared deadline, never one
// busy_timeout per batch (#434). The limit applies to discovery only.
async fn scan_permit(
    slots: &tokio::sync::Semaphore,
    deadline: tokio::time::Instant,
) -> Option<tokio::sync::SemaphorePermit<'_>> {
    if let Ok(permit) = slots.try_acquire() {
        return Some(permit);
    }
    if tokio::time::Instant::now() >= deadline {
        return None;
    }
    tokio::time::timeout_at(deadline, slots.acquire())
        .await
        .ok()?
        .ok()
}

/// Scan projects from all (or selected) providers
#[tauri::command]
pub async fn scan_all_projects(
    claude_path: Option<String>,
    active_providers: Option<Vec<String>>,
    custom_claude_paths: Option<Vec<CustomClaudePathParam>>,
    wsl_enabled: Option<bool>,
    wsl_excluded_distros: Option<Vec<String>>,
) -> Result<Vec<ListedProject>, String> {
    let providers_to_scan = active_providers.unwrap_or_else(|| {
        vec![
            "claude".to_string(),
            "codex".to_string(),
            "continue".to_string(),
            "pearai".to_string(),
            "copilot".to_string(),
            "gemini".to_string(),
            "goose".to_string(),
            "grok".to_string(),
            "hermes".to_string(),
            "kilo".to_string(),
            "kimi".to_string(),
            "forgecode".to_string(),
            "opencode".to_string(),
            "openinterpreter".to_string(),
            "pi".to_string(),
            "ompi".to_string(),
            "qoder".to_string(),
            "qwen".to_string(),
            "cline".to_string(),
            "crush".to_string(),
            "cursor".to_string(),
            "cursor-agent".to_string(),
            "cursor-acp".to_string(),
            "aider".to_string(),
            "amazonq".to_string(),
            "antigravity".to_string(),
            "codebuddy".to_string(),
            "kiro".to_string(),
            "llm".to_string(),
            "zed".to_string(),
            "openhands".to_string(),
            "trae".to_string(),
            "vibe".to_string(),
            "zcode".to_string(),
            "claude-ai".to_string(),
        ]
    });

    let mut all_projects = Vec::new();

    // Claude (default path)
    if providers_to_scan.iter().any(|p| p == "claude") {
        let claude_base = claude_path.or_else(providers::claude::get_base_path);
        if let Some(base) = claude_base {
            match crate::commands::project::scan_projects(base).await {
                Ok(mut projects) => {
                    for p in &mut projects {
                        if p.provider.is_none() {
                            p.provider = Some("claude".to_string());
                        }
                    }
                    all_projects.extend(projects.into_iter().map(ListedProject::from));
                }
                Err(e) => {
                    log::warn!("Claude scan failed: {e}");
                }
            }
        }

        // Claude (custom paths)
        if let Some(ref custom_paths) = custom_claude_paths {
            for custom in custom_paths {
                let custom_base = std::path::PathBuf::from(&custom.path);
                if let Err(e) = crate::utils::validate_custom_claude_path(&custom_base) {
                    log::warn!("Skipping invalid custom Claude path: {e}");
                    continue;
                }
                match crate::commands::project::scan_projects(custom.path.clone()).await {
                    Ok(mut projects) => {
                        for p in &mut projects {
                            if p.provider.is_none() {
                                p.provider = Some("claude".to_string());
                            }
                            p.custom_directory_label.clone_from(&custom.label);
                        }
                        all_projects.extend(projects.into_iter().map(ListedProject::from));
                    }
                    Err(e) => {
                        log::warn!("Custom Claude path scan failed ({}): {e}", custom.path);
                    }
                }
            }
        }
    }

    // Each provider reads an independent store. Keep slow SQLite waits
    // concurrent, and collect results in the order of the provider list.
    type SyncScanner = fn() -> Result<Vec<ClaudeProject>, String>;
    let sync_scanners: &[(&str, SyncScanner)] = &[
        ("codex", providers::codex::scan_projects),
        ("continue", providers::continue_dev::scan_projects),
        ("pearai", providers::pearai::scan_projects),
        ("gemini", providers::gemini::scan_projects),
        ("goose", providers::goose::scan_projects),
        ("grok", providers::grok::scan_projects),
        ("hermes", providers::hermes::scan_projects),
        ("kilo", providers::kilo::scan_projects),
        ("kimi", providers::kimi::scan_projects),
        ("forgecode", providers::forgecode::scan_projects),
        ("opencode", providers::opencode::scan_projects),
        ("openinterpreter", providers::openinterpreter::scan_projects),
        ("pi", providers::pi::scan_projects),
        ("ompi", providers::ompi::scan_projects),
        ("qoder", providers::qoder::scan_projects),
        ("qwen", providers::qwen::scan_projects),
        ("zed", providers::zed::scan_projects),
        ("openhands", providers::openhands::scan_projects),
        ("trae", providers::trae::scan_projects),
        ("vibe", providers::vibe::scan_projects),
        ("cline", providers::cline::scan_projects),
        ("cursor", providers::cursor::scan_projects),
        ("crush", providers::crush::scan_projects),
        ("cursor-agent", providers::cursor_agent::scan_projects),
        ("cursor-acp", providers::cursor_acp::scan_projects),
        ("aider", providers::aider::scan_projects),
        ("amazonq", providers::amazon_q::scan_projects),
        ("antigravity", providers::antigravity::scan_projects),
        ("codebuddy", providers::codebuddy::scan_projects),
        ("kiro", providers::kiro::scan_projects),
        ("llm", providers::llm::scan_projects),
        ("copilot", providers::copilot::scan_projects),
        ("zcode", providers::zcode::scan_projects),
        ("claude-ai", providers::claude_ai::scan_projects),
    ];

    let deadline = tokio::time::Instant::now() + SCAN_QUEUE_BUDGET;
    let mut scan_handles = Vec::new();
    for &(name, scan) in sync_scanners {
        if !providers_to_scan.iter().any(|p| p == name) {
            continue;
        }
        let permit = scan_permit(&PROJECT_SCANS, deadline).await;
        scan_handles.push(tauri::async_runtime::spawn_blocking(move || {
            // The blocking job owns the slot even if the caller goes away.
            let _permit = permit;
            let projects = scan().map(|projects| {
                let store = match name {
                    "opencode" => providers::opencode::get_base_path()
                        .map(|base| (base, OPENCODE_DB_FILE.to_string())),
                    "kilo" => providers::kilo::get_base_path()
                        .map(|base| (base, providers::kilo::db_file())),
                    _ => None,
                };
                if let Some((base, db)) = store {
                    sidebar::group_projects(&base, &db, projects)
                } else {
                    projects.into_iter().map(ListedProject::from).collect()
                }
            });
            (name, projects)
        }));
    }

    for handle in scan_handles {
        match handle.await {
            Ok((_, Ok(projects))) => all_projects.extend(projects),
            Ok((name, Err(e))) => log::warn!("{name} scan failed: {e}"),
            Err(join_err) => log::warn!("Provider scan task failed to join: {join_err}"),
        }
    }

    // WSL scanning. Resolving the distros runs `wsl.exe`, and every store is
    // read over `\\wsl.localhost`, so that work runs off the async runtime
    // (#827).
    if wsl_enabled.unwrap_or(false)
        && providers_to_scan
            .iter()
            .any(|p| matches!(p.as_str(), "claude" | "copilot"))
    {
        let excluded = wsl_excluded_distros.unwrap_or_default();
        let scan_claude = providers_to_scan.iter().any(|p| p == "claude");
        let distros = active_wsl_distros(excluded, scan_claude).await?;
        let scan_copilot = providers_to_scan.iter().any(|p| p == "copilot");
        // One Copilot list per distro, so each distro's Claude projects come
        // before its Copilot projects, distro by distro.
        let (distros, copilot_projects) = tauri::async_runtime::spawn_blocking(move || {
            let projects: Vec<Vec<ListedProject>> = distros
                .iter()
                .map(|(distro, home_path, _)| {
                    if scan_copilot {
                        scan_wsl_copilot(&distro.name, home_path)
                    } else {
                        Vec::new()
                    }
                })
                .collect();
            (distros, projects)
        })
        .await
        .map_err(|e| format!("Task join error: {e}"))?;

        for ((distro, _, claude_unc), copilot) in distros.iter().zip(copilot_projects) {
            if let Some(unc_path) = claude_unc {
                let wsl_label = format!("WSL: {}", distro.name);
                match crate::commands::project::scan_projects(
                    unc_path.to_string_lossy().to_string(),
                )
                .await
                {
                    Ok(mut projects) => {
                        for p in &mut projects {
                            if p.provider.is_none() {
                                p.provider = Some("claude".to_string());
                            }
                            p.custom_directory_label = Some(wsl_label.clone());
                        }
                        all_projects.extend(projects.into_iter().map(ListedProject::from));
                    }
                    Err(e) => {
                        log::warn!("WSL: Claude scan failed for '{}': {e}", distro.name);
                    }
                }
            }
            all_projects.extend(copilot);
        }
    }

    // Hide empty containers that have no session files regardless of provider.
    all_projects.retain(|row| row.project.session_count > 0);

    all_projects.sort_by(|a, b| {
        let (a, b) = (&a.project, &b.project);
        match (
            parse_rfc3339_utc(&a.last_modified),
            parse_rfc3339_utc(&b.last_modified),
        ) {
            (Some(a_ts), Some(b_ts)) => b_ts.cmp(&a_ts),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => b.last_modified.cmp(&a.last_modified),
        }
    });
    Ok(all_projects)
}

/// Optional ID projection for palette results. Keep the public Rust reader
/// and the existing wire command available to clients without a filter.
#[tauri::command(rename = "load_provider_sessions")]
pub async fn load_matching_provider_sessions(
    provider: String,
    project_path: String,
    exclude_sidechain: Option<bool>,
    session_ids: Option<Vec<String>>,
) -> Result<Vec<ListedSession>, String> {
    let Some(ids) = session_ids else {
        return load_provider_sessions(provider, project_path, exclude_sidechain).await;
    };
    // IDs are opaque comparisons, never paths. Use the normal provider
    // reader so its path validation, filters and parent metadata all apply.
    let ids: std::collections::HashSet<_> = ids.into_iter().collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut sessions = load_provider_sessions(provider, project_path, exclude_sidechain).await?;
    sessions.retain(|s| ids.contains(&s.session_id) || ids.contains(&s.actual_session_id));
    Ok(sessions)
}

/// Load sessions for a specific provider's project
pub async fn load_provider_sessions(
    provider: String,
    project_path: String,
    exclude_sidechain: Option<bool>,
) -> Result<Vec<ListedSession>, String> {
    if matches!(provider.as_str(), "opencode" | "kilo") {
        return tauri::async_runtime::spawn_blocking(move || {
            if provider == "kilo" {
                return providers::kilo::load_listed_sessions(&project_path);
            }
            let base = providers::opencode::get_base_path().ok_or("OpenCode not found")?;
            sidebar::load_listed_sessions_at(&base, OPENCODE_DB_FILE, &project_path)
        })
        .await
        .map_err(|e| format!("Task join error: {e}"))?;
    }
    load_plain_provider_sessions(provider, project_path, exclude_sidechain)
        .await
        .map(|sessions| sessions.into_iter().map(ListedSession::from).collect())
}

async fn load_plain_provider_sessions(
    provider: String,
    project_path: String,
    exclude_sidechain: Option<bool>,
) -> Result<Vec<ClaudeSession>, String> {
    let exclude = exclude_sidechain.unwrap_or(false);

    if provider == "claude" {
        let mut sessions =
            crate::commands::session::load_project_sessions(project_path, Some(exclude)).await?;
        for s in &mut sessions {
            if s.provider.is_none() {
                s.provider = Some("claude".to_string());
            }
        }
        return Ok(sessions);
    }

    tauri::async_runtime::spawn_blocking(move || match provider.as_str() {
        "codex" => providers::codex::load_sessions(&project_path, exclude),
        "continue" => providers::continue_dev::load_sessions(&project_path, exclude),
        "pearai" => providers::pearai::load_sessions(&project_path, exclude),
        "copilot" => providers::copilot::load_sessions(&project_path, exclude),
        "zcode" => providers::zcode::load_sessions(&project_path, exclude),
        "gemini" => providers::gemini::load_sessions(&project_path, exclude),
        "goose" => providers::goose::load_sessions(&project_path, exclude),
        "grok" => providers::grok::load_sessions(&project_path, exclude),
        "hermes" => providers::hermes::load_sessions(&project_path, exclude),
        "kimi" => providers::kimi::load_sessions(&project_path, exclude),
        "forgecode" => providers::forgecode::load_sessions(&project_path, exclude),
        "openinterpreter" => providers::openinterpreter::load_sessions(&project_path, exclude),
        "pi" => providers::pi::load_sessions(&project_path, exclude),
        "ompi" => providers::ompi::load_sessions(&project_path, exclude),
        "qoder" => providers::qoder::load_sessions(&project_path, exclude),
        "qwen" => providers::qwen::load_sessions(&project_path, exclude),
        "cline" => providers::cline::load_sessions(&project_path, exclude),
        "crush" => providers::crush::load_sessions(&project_path, exclude),
        "cursor" => providers::cursor::load_sessions(&project_path, exclude),
        "cursor-agent" => providers::cursor_agent::load_sessions(&project_path, exclude),
        "cursor-acp" => providers::cursor_acp::load_sessions(&project_path, exclude),
        "aider" => providers::aider::load_sessions(&project_path, exclude),
        "amazonq" => providers::amazon_q::load_sessions(&project_path, exclude),
        "antigravity" => providers::antigravity::load_sessions(&project_path, exclude),
        "codebuddy" => providers::codebuddy::load_sessions(&project_path, exclude),
        "kiro" => providers::kiro::load_sessions(&project_path, exclude),
        "llm" => providers::llm::load_sessions(&project_path, exclude),
        "zed" => providers::zed::load_sessions(&project_path, exclude),
        "openhands" => providers::openhands::load_sessions(&project_path, exclude),
        "trae" => providers::trae::load_sessions(&project_path, exclude),
        "vibe" => providers::vibe::load_sessions(&project_path, exclude),
        "claude-ai" => providers::claude_ai::load_sessions(&project_path, exclude),
        _ => Err(format!("Unknown provider: {provider}")),
    })
    .await
    .map_err(|e| format!("Task join error: {e}"))?
}

fn sort_sessions_by_recency(sessions: &mut [ClaudeSession]) {
    sessions.sort_by(|a, b| {
        match (
            parse_rfc3339_utc(&a.last_message_time),
            parse_rfc3339_utc(&b.last_message_time),
        ) {
            (Some(a_ts), Some(b_ts)) => b_ts.cmp(&a_ts),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => b.last_modified.cmp(&a.last_modified),
        }
    });
}

/// Load a page of sessions for a provider's project.
///
/// Claude uses a cache-aware fast path that avoids parsing every JSONL file.
/// Other providers enumerate their stores on a blocking thread. Providers
/// with stable sources can reuse individual summaries between scans.
#[tauri::command]
pub async fn load_provider_sessions_page(
    provider: String,
    project_path: String,
    exclude_sidechain: Option<bool>,
    offset: Option<usize>,
    limit: Option<usize>,
    anchor_session_path: Option<String>,
) -> Result<crate::commands::session::SessionPage<ListedSession>, String> {
    let offset = offset.unwrap_or(0);
    let limit_requested = limit;
    let limit = limit.unwrap_or(250).clamp(1, 500);

    if provider == "claude" {
        let mut page = crate::commands::session::load_project_sessions_page(
            project_path,
            exclude_sidechain,
            Some(offset),
            Some(limit),
        )
        .await?;
        for session in &mut page.sessions {
            if session.provider.is_none() {
                session.provider = Some("claude".to_string());
            }
        }
        return Ok(crate::commands::session::SessionPage {
            sessions: page.sessions.into_iter().map(ListedSession::from).collect(),
            total: page.total,
            subagent_count: None,
            offset: page.offset,
            limit: page.limit,
            next_offset: page.next_offset,
            has_more: page.has_more,
        });
    }

    if matches!(provider.as_str(), "opencode" | "kilo") {
        let sessions = load_provider_sessions(provider, project_path, exclude_sidechain).await?;
        // A zero limit with an anchor asks only for the selected branch.
        let limit = if limit_requested == Some(0) && anchor_session_path.is_some() {
            0
        } else {
            limit
        };
        return Ok(sidebar::page(
            sessions,
            offset,
            limit,
            anchor_session_path.as_deref(),
        ));
    }

    let mut sessions =
        load_plain_provider_sessions(provider.clone(), project_path, exclude_sidechain).await?;
    for session in &mut sessions {
        if session.provider.is_none() {
            session.provider = Some(provider.clone());
        }
    }
    sort_sessions_by_recency(&mut sessions);

    let total = sessions.len();
    let page_sessions: Vec<_> = sessions
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(ListedSession::from)
        .collect();
    let next_offset = offset.saturating_add(page_sessions.len());

    Ok(crate::commands::session::SessionPage {
        sessions: page_sessions,
        total,
        subagent_count: None,
        offset,
        limit,
        next_offset,
        has_more: next_offset < total,
    })
}

/// Look up the selected session by file path, for a list that only reloaded
/// its first page.
///
/// `Ok(None)` means the session is gone. Only Claude has a single-file path
/// (and a metadata cache); other providers return an error, which the frontend
/// treats as "unknown" and falls back to its previous behavior.
#[tauri::command]
pub async fn load_provider_session_by_path(
    provider: String,
    project_path: String,
    file_path: String,
    exclude_sidechain: Option<bool>,
) -> Result<Option<ClaudeSession>, String> {
    if provider != "claude" {
        return Err(format!(
            "Single-session lookup is not supported for provider: {provider}"
        ));
    }
    let session = tauri::async_runtime::spawn_blocking(move || {
        crate::commands::session::find_project_session_by_path(
            &project_path,
            &file_path,
            exclude_sidechain,
        )
    })
    .await
    .map_err(|e| format!("Task join error: {e}"))??;
    Ok(session.map(|mut session| {
        if session.provider.is_none() {
            session.provider = Some("claude".to_string());
        }
        session
    }))
}

/// Default / maximum page size for `load_provider_messages_paginated`.
const DEFAULT_MESSAGE_PAGE_SIZE: usize = 200;
pub(crate) const MAX_MESSAGE_PAGE_LIMIT: usize = 500;

/// Load raw (pre-merge) messages for a non-Claude provider.
/// Single source of truth for the provider dispatch — used by both the full
/// and the paginated entry points so they cannot drift.
fn load_non_claude_messages(
    provider: &str,
    session_path: &str,
) -> Result<Vec<ClaudeMessage>, String> {
    match provider {
        "codex" => providers::codex::load_messages(session_path),
        "continue" => providers::continue_dev::load_messages(session_path),
        "pearai" => providers::pearai::load_messages(session_path),
        "copilot" => providers::copilot::load_messages(session_path),
        "zcode" => providers::zcode::load_messages(session_path),
        "gemini" => providers::gemini::load_messages(session_path),
        "goose" => providers::goose::load_messages(session_path),
        "grok" => providers::grok::load_messages(session_path),
        "hermes" => providers::hermes::load_messages(session_path),
        "kilo" => providers::kilo::load_messages(session_path),
        "kimi" => providers::kimi::load_messages(session_path),
        "forgecode" => providers::forgecode::load_messages(session_path),
        "opencode" => providers::opencode::load_messages(session_path),
        "openinterpreter" => providers::openinterpreter::load_messages(session_path),
        "pi" => providers::pi::load_messages(session_path),
        "ompi" => providers::ompi::load_messages(session_path),
        "qoder" => providers::qoder::load_messages(session_path),
        "qwen" => providers::qwen::load_messages(session_path),
        "cline" => providers::cline::load_messages(session_path),
        "crush" => providers::crush::load_messages(session_path),
        "cursor" => providers::cursor::load_messages(session_path),
        "cursor-agent" => providers::cursor_agent::load_messages(session_path),
        "cursor-acp" => providers::cursor_acp::load_messages(session_path),
        "aider" => providers::aider::load_messages(session_path),
        "amazonq" => providers::amazon_q::load_messages(session_path),
        "antigravity" => providers::antigravity::load_messages(session_path),
        "codebuddy" => providers::codebuddy::load_messages(session_path),
        "kiro" => providers::kiro::load_messages(session_path),
        "llm" => providers::llm::load_messages(session_path),
        "zed" => providers::zed::load_messages(session_path),
        "openhands" => providers::openhands::load_messages(session_path),
        "trae" => providers::trae::load_messages(session_path),
        "vibe" => providers::vibe::load_messages(session_path),
        "claude-ai" => providers::claude_ai::load_messages(session_path),
        _ => Err(format!("Unknown provider: {provider}")),
    }
}

/// Load messages from a specific provider's session
#[tauri::command]
pub async fn load_provider_messages(
    provider: String,
    session_path: String,
) -> Result<Vec<ClaudeMessage>, String> {
    if provider == "claude" {
        let mut messages = crate::commands::session::load_session_messages(session_path).await?;
        for m in &mut messages {
            if m.provider.is_none() {
                m.provider = Some("claude".to_string());
            }
        }
        return Ok(merge_tool_execution_messages(messages));
    }

    tauri::async_runtime::spawn_blocking(move || {
        load_non_claude_messages(&provider, &session_path).map(merge_tool_execution_messages)
    })
    .await
    .map_err(|e| format!("Task join error: {e}"))?
}

/// Paginated variant of `load_provider_messages` (chat-style: offset 0 = newest).
///
/// - `claude` uses the mmap fast path (`load_session_messages_paginated`):
///   offsets are in PRE-merge index space (stable across pages, consistent with
///   `get_session_message_count`), and tool-result merging is applied WITHIN
///   the returned window. A `tool_result` whose matching `tool_use` lives in an
///   older, unloaded page stays unmerged and renders via the standalone
///   `tool_result` renderers — a boundary-only artifact.
/// - Codex and Open Interpreter index merged display rows and replay the selected records.
/// - Other providers share versioned, merged rows across page, offset and
///   find requests when the sources are stable and the rows fit in memory.
#[tauri::command]
pub async fn load_provider_messages_paginated(
    provider: String,
    session_path: String,
    offset: Option<usize>,
    limit: Option<usize>,
    exclude_sidechain: Option<bool>,
) -> Result<MessagePage, String> {
    let offset = offset.unwrap_or(0);
    let limit = limit
        .unwrap_or(DEFAULT_MESSAGE_PAGE_SIZE)
        .clamp(1, MAX_MESSAGE_PAGE_LIMIT);

    if provider == "claude" {
        let mut page = crate::commands::session::load_session_messages_paginated(
            session_path,
            offset,
            limit,
            exclude_sidechain,
        )
        .await?;
        for m in &mut page.messages {
            if m.provider.is_none() {
                m.provider = Some("claude".to_string());
            }
        }
        page.messages = merge_tool_execution_messages(page.messages);
        return Ok(page);
    }

    tauri::async_runtime::spawn_blocking(move || {
        if provider == "codex" {
            return providers::codex::window::page(&session_path, offset, limit);
        }
        if provider == "openinterpreter" {
            return providers::openinterpreter::page(&session_path, offset, limit);
        }
        let exclude = exclude_sidechain.unwrap_or(false);
        let page = window::read(
            &provider,
            &session_path,
            limit,
            |rows| window::page(rows.messages, offset, limit, exclude),
            |packed, _| packed.page(offset, limit, exclude),
        )?;
        crate::commands::watcher::recent::viewed(&session_path);
        Ok(page)
    })
    .await
    .map_err(|e| format!("Task join error: {e}"))?
}

/// Find how far from the NEWEST visible message a uuid sits (0 = newest).
/// Returns `None` when the uuid is not present. Loading a chat-style window
/// with `offset = 0, limit = result + 1` guarantees the message is included —
/// this powers deep links (global search jumps) into unloaded regions without
/// falling back to a full-session load.
///
/// Offsets are in the same index space as `load_provider_messages_paginated`
/// for the given provider (pre-merge for claude, post-merge otherwise).
#[tauri::command]
pub async fn get_provider_message_offset(
    provider: String,
    session_path: String,
    message_uuid: String,
    exclude_sidechain: Option<bool>,
) -> Result<Option<usize>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        if provider == "claude" {
            return crate::commands::session::get_session_message_offset(
                session_path,
                message_uuid,
                exclude_sidechain,
            );
        }

        if provider == "codex" {
            return providers::codex::window::offset(&session_path, &message_uuid);
        }
        if provider == "openinterpreter" {
            return providers::openinterpreter::offset(&session_path, &message_uuid);
        }
        let exclude = exclude_sidechain.unwrap_or(false);
        window::read(
            &provider,
            &session_path,
            0,
            |rows| window::offset(&rows.messages, &message_uuid, exclude),
            |packed, _| Some(packed.offset(&message_uuid, exclude)),
        )
    })
    .await
    .map_err(|e| format!("Task join error: {e}"))?
}

/// Providers whose entries link to their predecessor, so a session can fork:
/// Claude Code (`parentUuid`) and the Pi format (`id`/`parentId`, `pi` and
/// `ompi`). Every other provider records one linear list.
const BRANCHING_PROVIDER_IDS: &[&str] = &["claude", "pi", "ompi"];

/// Where the session's conversation forks (#782): an edited prompt,
/// `/rewind`, or resuming from an earlier point leaves the old continuation
/// in the file next to the new one. Read from the whole file, so a window
/// loaded by `load_provider_messages_paginated` can be filtered to one path
/// whether or not the fork itself is loaded. Empty for providers that cannot
/// fork.
#[tauri::command]
pub async fn get_conversation_branches(
    provider: String,
    session_path: String,
) -> Result<crate::commands::session::ConversationBranches, String> {
    if !BRANCHING_PROVIDER_IDS.contains(&provider.as_str()) {
        return Ok(crate::commands::session::ConversationBranches::default());
    }
    tauri::async_runtime::spawn_blocking(move || {
        if provider == "claude" {
            return crate::commands::session::claude_conversation_branches(Path::new(
                &session_path,
            ));
        }
        window::read(
            &provider,
            &session_path,
            0,
            |rows| rows.branches.as_deref().cloned().unwrap_or_default(),
            |_, branches| branches.as_deref().cloned(),
        )
    })
    .await
    .map_err(|e| format!("Task join error: {e}"))?
}

/// Both variants apply the scope before capping. Some providers report
/// store errors, while others tolerate unreadable entries individually.
enum SearchAdapter {
    Direct(fn(&str, usize, &SearchFilters<'_>) -> Vec<ClaudeMessage>),
    Fallible(fn(&str, usize, &SearchFilters<'_>) -> Result<Vec<ClaudeMessage>, String>),
}

type Adapter = (&'static str, &'static str, SearchAdapter);

/// Search adapters other than Claude and Codex, in the order they are
/// searched: provider id, name for logs, adapter.
const SEARCH_ADAPTERS: [Adapter; 33] = [
    (
        "continue",
        "Continue",
        SearchAdapter::Fallible(providers::continue_dev::search_with_filters),
    ),
    (
        "pearai",
        "PearAI",
        SearchAdapter::Fallible(providers::pearai::search_with_filters),
    ),
    (
        "gemini",
        "Gemini",
        SearchAdapter::Fallible(providers::gemini::search_with_filters),
    ),
    (
        "goose",
        "Goose",
        SearchAdapter::Fallible(providers::goose::search_with_filters),
    ),
    (
        "grok",
        "Grok",
        SearchAdapter::Fallible(providers::grok::search_with_filters),
    ),
    (
        "kimi",
        "Kimi",
        SearchAdapter::Fallible(providers::kimi::search_with_filters),
    ),
    (
        "vibe",
        "Vibe",
        SearchAdapter::Fallible(providers::vibe::search_with_filters),
    ),
    (
        "forgecode",
        "ForgeCode",
        SearchAdapter::Fallible(providers::forgecode::search_with_filters),
    ),
    (
        "kilo",
        "Kilo",
        SearchAdapter::Fallible(providers::kilo::search_with_filters),
    ),
    (
        "opencode",
        "OpenCode",
        SearchAdapter::Fallible(providers::opencode::search_with_filters),
    ),
    (
        "openinterpreter",
        "Open Interpreter",
        SearchAdapter::Direct(providers::openinterpreter::search_with_filters),
    ),
    (
        "pi",
        "Pi",
        SearchAdapter::Direct(providers::pi::search_with_filters),
    ),
    (
        "ompi",
        "oh-my-pi",
        SearchAdapter::Direct(providers::ompi::search_with_filters),
    ),
    (
        "hermes",
        "Hermes Agent",
        SearchAdapter::Direct(providers::hermes::search_with_filters),
    ),
    (
        "zcode",
        "Z Code",
        SearchAdapter::Fallible(providers::zcode::search_with_filters),
    ),
    (
        "qoder",
        "Qoder",
        SearchAdapter::Direct(providers::qoder::search_with_filters),
    ),
    (
        "qwen",
        "Qwen",
        SearchAdapter::Direct(providers::qwen::search_with_filters),
    ),
    (
        "cline",
        "Cline",
        SearchAdapter::Direct(providers::cline::search_with_filters),
    ),
    (
        "crush",
        "Crush",
        SearchAdapter::Direct(providers::crush::search_with_filters),
    ),
    (
        "cursor",
        "Cursor",
        SearchAdapter::Fallible(providers::cursor::search_with_filters),
    ),
    (
        "cursor-agent",
        "Cursor Agent",
        SearchAdapter::Direct(providers::cursor_agent::search_with_filters),
    ),
    (
        "cursor-acp",
        "Cursor ACP",
        SearchAdapter::Direct(providers::cursor_acp::search_with_filters),
    ),
    (
        "aider",
        "Aider",
        SearchAdapter::Direct(providers::aider::search_with_filters),
    ),
    (
        "amazonq",
        "Amazon Q",
        SearchAdapter::Fallible(providers::amazon_q::search_with_filters),
    ),
    (
        "antigravity",
        "Antigravity",
        SearchAdapter::Fallible(providers::antigravity::search_with_filters),
    ),
    (
        "codebuddy",
        "CodeBuddy",
        SearchAdapter::Fallible(providers::codebuddy::search_with_filters),
    ),
    (
        "kiro",
        "Kiro",
        SearchAdapter::Fallible(providers::kiro::search_with_filters),
    ),
    (
        "llm",
        "llm",
        SearchAdapter::Fallible(providers::llm::search_with_filters),
    ),
    (
        "zed",
        "Zed",
        SearchAdapter::Fallible(providers::zed::search_with_filters),
    ),
    (
        "openhands",
        "OpenHands",
        SearchAdapter::Direct(providers::openhands::search_with_filters),
    ),
    (
        "trae",
        "Trae",
        SearchAdapter::Direct(providers::trae::search_with_filters),
    ),
    (
        "claude-ai",
        "claude.ai export",
        SearchAdapter::Direct(providers::claude_ai::search_with_filters),
    ),
    // Unified GitHub Copilot search (CLI + Desktop + VS Code Copilot Chat).
    (
        "copilot",
        "Copilot",
        SearchAdapter::Direct(providers::copilot::search_with_filters),
    ),
];

/// The two halves are independent. Cap concurrency to avoid opening
/// dozens of large histories at once. Reassemble in table order because
/// equal priority and time preserve that order in the global result.
fn search_adapters(
    query: &str,
    providers: &[String],
    filters: &serde_json::Value,
    max_results: usize,
) -> Vec<ClaudeMessage> {
    let filters = SearchFilters::parse(filters);
    let selected: Vec<_> = SEARCH_ADAPTERS
        .iter()
        .filter(|(id, _, _)| providers.iter().any(|p| p == id))
        .collect();
    let scan = |batch: &[&Adapter]| {
        let mut hits = Vec::new();
        for (_, label, search) in batch {
            let found = match search {
                SearchAdapter::Direct(read) => read(query, max_results, &filters),
                SearchAdapter::Fallible(read) => match read(query, max_results, &filters) {
                    Ok(found) => found,
                    Err(e) => {
                        log::warn!("{label} search failed: {e}");
                        continue;
                    }
                },
            };
            hits.extend(found);
        }
        hits
    };
    if selected.len() < 2 {
        return scan(&selected);
    }
    let (left, right) = selected.split_at(selected.len().div_ceil(2));
    let (mut first, second) = rayon::join(|| scan(left), || scan(right));
    first.extend(second);
    first
}

/// Search across all (or selected) providers
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn search_all_providers(
    claude_path: Option<String>,
    query: String,
    active_providers: Option<Vec<String>>,
    wsl_providers: Option<Vec<String>>,
    filters: Option<Value>,
    limit: Option<usize>,
    custom_claude_paths: Option<Vec<CustomClaudePathParam>>,
    wsl_enabled: Option<bool>,
    wsl_excluded_distros: Option<Vec<String>>,
) -> Result<Vec<ClaudeMessage>, String> {
    let max_results = limit.unwrap_or(100);
    let search_filters =
        filters.unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::default()));
    crate::commands::session::validate_search_filters(&search_filters)?;
    // Nothing can be returned: do not walk any store.
    if max_results == 0 {
        return Ok(Vec::new());
    }

    let providers_to_search = active_providers.unwrap_or_else(|| {
        vec![
            "claude".to_string(),
            "codex".to_string(),
            "continue".to_string(),
            "pearai".to_string(),
            "copilot".to_string(),
            "gemini".to_string(),
            "goose".to_string(),
            "grok".to_string(),
            "hermes".to_string(),
            "kilo".to_string(),
            "kimi".to_string(),
            "forgecode".to_string(),
            "opencode".to_string(),
            "openinterpreter".to_string(),
            "pi".to_string(),
            "ompi".to_string(),
            "qoder".to_string(),
            "qwen".to_string(),
            "cline".to_string(),
            "crush".to_string(),
            "cursor".to_string(),
            "cursor-agent".to_string(),
            "cursor-acp".to_string(),
            "aider".to_string(),
            "amazonq".to_string(),
            "antigravity".to_string(),
            "codebuddy".to_string(),
            "kiro".to_string(),
            "llm".to_string(),
            "zed".to_string(),
            "openhands".to_string(),
            "trae".to_string(),
            "vibe".to_string(),
            "zcode".to_string(),
            "claude-ai".to_string(),
        ]
    });
    // Native loaders use the full active provider selection. WSL loaders use
    // only providers with explicit UNC-path support, so a mixed selection such
    // as ["claude", "codex"] keeps native Codex search while routing only
    // Claude to WSL.
    let wsl_search_providers =
        select_wsl_search_providers(&providers_to_search, wsl_providers.as_deref());

    let mut all_results = Vec::new();

    // Claude
    if providers_to_search.iter().any(|p| p == "claude") {
        let claude_base = claude_path.or_else(providers::claude::get_base_path);
        if let Some(base) = claude_base {
            match crate::commands::session::search_messages(
                base,
                query.clone(),
                search_filters.clone(),
                Some(max_results),
            )
            .await
            {
                Ok(mut results) => {
                    for m in &mut results {
                        if m.provider.is_none() {
                            m.provider = Some("claude".to_string());
                        }
                    }
                    all_results.extend(results);
                }
                Err(e) => {
                    log::warn!("Claude search failed: {e}");
                }
            }
        }

        // Claude search (custom paths)
        if let Some(ref custom_paths) = custom_claude_paths {
            for custom in custom_paths {
                let custom_base = std::path::PathBuf::from(&custom.path);
                if crate::utils::validate_custom_claude_path(&custom_base).is_err() {
                    continue;
                }
                match crate::commands::session::search_messages(
                    custom.path.clone(),
                    query.clone(),
                    search_filters.clone(),
                    Some(max_results),
                )
                .await
                {
                    Ok(mut results) => {
                        for m in &mut results {
                            if m.provider.is_none() {
                                m.provider = Some("claude".to_string());
                            }
                        }
                        all_results.extend(results);
                    }
                    Err(e) => {
                        log::warn!("Custom Claude path search failed ({}): {e}", custom.path);
                    }
                }
            }
        }
    }

    // All native synchronous readers, including Codex, stay off the
    // async runtime's worker threads.
    let adapter_hits = {
        let include_codex = providers_to_search.iter().any(|p| p == "codex");
        let (query, filters) = (query.clone(), search_filters.clone());
        tauri::async_runtime::spawn_blocking(move || {
            let mut hits = Vec::new();
            if include_codex {
                match providers::codex::search(&query, max_results, &filters) {
                    Ok(results) => hits = results,
                    Err(e) => log::warn!("Codex search failed: {e}"),
                }
            }
            hits.extend(search_adapters(
                &query,
                &providers_to_search,
                &filters,
                max_results,
            ));
            hits
        })
        .await
        .map_err(|e| format!("Task join error: {e}"))?
    };
    all_results.extend(adapter_hits);

    // WSL search. Resolving the distros runs `wsl.exe`, and every store below
    // is read over `\\wsl.localhost`: all of it blocks, so it runs off the
    // async runtime (#827).
    if wsl_enabled.unwrap_or(false) && !wsl_search_providers.is_empty() {
        let excluded = wsl_excluded_distros.unwrap_or_default();
        let search_claude = wsl_search_providers.iter().any(|p| p == "claude");
        let distros = active_wsl_distros(excluded, search_claude).await?;
        let search_copilot = wsl_search_providers.iter().any(|p| p == "copilot");
        // One Copilot hit list per distro, so hits keep the distro-by-distro
        // order (Claude, then Copilot) that ties in the sort below fall back on.
        let (query_copy, filters_copy) = (query.clone(), search_filters.clone());
        let (distros, copilot_hits) = tauri::async_runtime::spawn_blocking(move || {
            let filters = SearchFilters::parse(&filters_copy);
            let hits: Vec<Vec<ClaudeMessage>> = distros
                .iter()
                .map(|(distro, home_path, _)| {
                    let mut hits = Vec::new();
                    if search_copilot {
                        search_wsl_copilot(
                            &mut hits,
                            &distro.name,
                            home_path,
                            &query_copy,
                            &filters,
                            max_results,
                        );
                    }
                    hits
                })
                .collect();
            (distros, hits)
        })
        .await
        .map_err(|e| format!("Task join error: {e}"))?;

        for ((distro, _, claude_unc), copilot) in distros.iter().zip(copilot_hits) {
            if let Some(unc_path) = claude_unc {
                match crate::commands::session::search_messages(
                    unc_path.to_string_lossy().to_string(),
                    query.clone(),
                    search_filters.clone(),
                    Some(max_results),
                )
                .await
                {
                    Ok(mut results) => {
                        for m in &mut results {
                            if m.provider.is_none() {
                                m.provider = Some("claude".to_string());
                            }
                        }
                        all_results.extend(results);
                    }
                    Err(e) => {
                        log::warn!("WSL Claude search failed for '{}': {e}", distro.name);
                    }
                }
            }
            all_results.extend(copilot);
        }
    }

    // Prefer the user's matching prompts, then displayable assistant text,
    // while preserving tool-only matches after conversational results.
    let query_lower = query.to_lowercase();
    rank_global_results(&mut all_results, &query_lower);
    all_results.truncate(max_results);

    Ok(all_results)
}

/// Search a WSL distro's Copilot stores: the CLI store and the VS Code
/// (Server, Insiders, …) chat stores under its home. Blocking: every path is
/// probed and read over `\\wsl.localhost`.
fn search_wsl_copilot(
    out: &mut Vec<ClaudeMessage>,
    distro: &str,
    home_path: &Path,
    query: &str,
    filters: &SearchFilters<'_>,
    max_results: usize,
) {
    let copilot_base = crate::wsl::resolve_wsl_provider_path(distro, &home_path.join(".copilot"))
        .map(|p| p.to_string_lossy().to_string());

    let vscode_bases: Vec<(PathBuf, &'static str)> = wsl_vscode_user_data_paths(home_path)
        .into_iter()
        .filter_map(|(linux_path, editor_label)| {
            crate::wsl::resolve_wsl_provider_path(distro, &linux_path)
                .map(|unc| (unc, editor_label))
        })
        .collect();

    let canonical_index = select_wsl_vscode_base_index(&vscode_bases);
    let canonical_vscode = canonical_index.map(|idx| vscode_bases[idx].0.clone());
    if copilot_base.is_some() || canonical_vscode.is_some() {
        out.extend(providers::copilot::search_from_paths_with_filters(
            copilot_base.as_deref(),
            canonical_vscode.as_deref(),
            query,
            max_results,
            filters,
        ));
    }

    for (idx, (unc_path, _)) in vscode_bases.into_iter().enumerate() {
        if Some(idx) == canonical_index {
            continue;
        }
        out.extend(providers::copilot::search_from_paths_with_filters(
            None,
            Some(unc_path.as_path()),
            query,
            max_results,
            filters,
        ));
    }
}

/// An active WSL distro, its home, and its Claude store when asked for and
/// present (as a `\\wsl.localhost` path).
type ActiveWslDistro = (crate::wsl::WslDistro, PathBuf, Option<PathBuf>);

/// The non-excluded WSL distros whose home resolves, run on the blocking
/// pool: detection reads the registry, a home lookup can run `wsl.exe`, and
/// the Claude store is probed over `\\wsl.localhost`.
async fn active_wsl_distros(
    excluded: Vec<String>,
    with_claude: bool,
) -> Result<Vec<ActiveWslDistro>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut result = Vec::new();
        for distro in crate::wsl::detect_distros() {
            if excluded.contains(&distro.name) {
                continue;
            }
            match crate::wsl::resolve_home_path(&distro.name) {
                Ok(home_path) => {
                    let claude_unc = with_claude
                        .then(|| {
                            crate::wsl::resolve_wsl_provider_path(
                                &distro.name,
                                &home_path.join(".claude"),
                            )
                        })
                        .flatten();
                    result.push((distro, home_path, claude_unc));
                }
                Err(e) => {
                    log::warn!("WSL: Could not resolve home for '{}': {e}", distro.name);
                }
            }
        }
        result
    })
    .await
    .map_err(|e| format!("Task join error: {e}"))
}

/// List a WSL distro's Copilot projects: one scan of the CLI store plus the
/// canonical VS Code root, then one per other VS Code-family root so each is
/// shown under its own label. Blocking: every store is read over
/// `\\wsl.localhost`.
fn scan_wsl_copilot(distro: &str, home_path: &Path) -> Vec<ListedProject> {
    let wsl_label = format!("WSL: {distro}");
    let mut projects = Vec::new();
    let copilot_base = crate::wsl::resolve_wsl_provider_path(distro, &home_path.join(".copilot"))
        .map(|p| p.to_string_lossy().to_string());

    let vscode_bases: Vec<(PathBuf, &'static str)> = wsl_vscode_user_data_paths(home_path)
        .into_iter()
        .filter_map(|(linux_path, editor_label)| {
            crate::wsl::resolve_wsl_provider_path(distro, &linux_path)
                .map(|unc| (unc, editor_label))
        })
        .collect();

    // The canonical Stable VS Code root when present; if only Insiders or
    // VSCodium exists, keep that source's label instead of plain Stable.
    let canonical_index = select_wsl_vscode_base_index(&vscode_bases);
    let canonical_vscode = canonical_index.map(|idx| vscode_bases[idx].0.clone());
    let canonical_label = canonical_index
        .map(|idx| {
            let editor_label = vscode_bases[idx].1;
            if editor_label == "VS Code Server" {
                wsl_label.clone()
            } else {
                format!("{wsl_label} ({editor_label})")
            }
        })
        .unwrap_or_else(|| wsl_label.clone());
    if copilot_base.is_some() || canonical_vscode.is_some() {
        match providers::copilot::scan_projects_from_paths(
            copilot_base.as_deref(),
            canonical_vscode.as_deref(),
            Some(&canonical_label),
        ) {
            Ok(found) => projects.extend(found.into_iter().map(ListedProject::from)),
            Err(e) => log::warn!("WSL: Copilot scan failed for '{distro}': {e}"),
        }
    }

    for (idx, (unc_path, editor_label)) in vscode_bases.into_iter().enumerate() {
        if Some(idx) == canonical_index {
            continue;
        }
        let label = format!("{wsl_label} ({editor_label})");
        match providers::copilot::scan_projects_from_paths(
            None,
            Some(unc_path.as_path()),
            Some(&label),
        ) {
            Ok(found) => projects.extend(found.into_iter().map(ListedProject::from)),
            Err(e) => {
                log::warn!("WSL: Copilot ({editor_label}) scan failed for '{distro}': {e}");
            }
        }
    }
    projects
}

fn wsl_vscode_user_data_paths(home_path: &Path) -> Vec<(PathBuf, &'static str)> {
    vec![
        (home_path.join(".vscode-server/data/User"), "VS Code Server"),
        (
            home_path.join(".vscode-server-insiders/data/User"),
            "VS Code Insiders Server",
        ),
        (
            home_path.join(".vscodium-server/data/User"),
            "VSCodium Server",
        ),
    ]
}

fn select_wsl_vscode_base_index(bases: &[(PathBuf, &'static str)]) -> Option<usize> {
    bases
        .iter()
        .position(|(_, label)| *label == "VS Code Server")
        .or_else(|| (!bases.is_empty()).then_some(0))
}

/// Merge tool execution messages into display-friendly message groups.
fn merge_tool_execution_messages(messages: Vec<ClaudeMessage>) -> Vec<ClaudeMessage> {
    use crate::models::tool_results::{append_content_block, is_tool_result, ToolOwners};
    // Both provenance and merging act only on user result blocks. A text
    // conversation or a window of pending calls can keep its original buffer.
    let has_results = messages.iter().any(|msg| {
        msg.message_type == "user"
            && msg
                .content
                .as_ref()
                .and_then(Value::as_array)
                .is_some_and(|blocks| blocks.iter().any(is_tool_result))
    });
    if !has_results {
        return messages;
    }

    let mut owners = ToolOwners::default();
    let mut merged: Vec<ClaudeMessage> = Vec::with_capacity(messages.len());

    for mut msg in messages {
        if msg.message_type != "user" {
            owners.remember(&msg, merged.len());
            merged.push(msg);
            continue;
        }

        // Associate raw metadata with its source result before moving that block.
        // Other providers own their normalized shapes and are left untouched.
        if msg.provider.as_deref() == Some("claude") {
            if let (Some(raw), Some(blocks)) = (
                msg.tool_use_result.as_ref(),
                msg.content.as_mut().and_then(Value::as_array_mut),
            ) {
                let indices: Vec<usize> = blocks
                    .iter()
                    .enumerate()
                    .filter(|(_, block)| is_tool_result(block))
                    .map(|(index, _)| index)
                    .collect();
                if let Some(&index) = indices.first() {
                    let block = blocks[index].as_object_mut().expect("typed result block");
                    let assigned = indices.len() == 1 && !block.contains_key("toolUseResult");
                    if assigned {
                        block.insert("toolUseResult".into(), raw.clone());
                    }
                    let source = crate::models::ToolUseResultSource {
                        message_uuid: msg.uuid.clone(),
                        session_id: msg.session_id.clone(),
                        content_index: index,
                        association: if assigned {
                            "single_result"
                        } else {
                            "unassigned"
                        }
                        .into(),
                        result_content_indices: if assigned { None } else { Some(indices) },
                        unassigned_tool_use_result: if assigned { None } else { Some(raw.clone()) },
                    };
                    block
                        .entry("toolUseResultSource")
                        .or_insert_with(|| serde_json::to_value(source).expect("JSON provenance"));
                }
            }
        }

        if !owners.move_results(&mut msg, |i, block| {
            append_content_block(&mut merged[i], block);
        }) {
            merged.push(msg);
        }
    }

    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::SandboxHome;
    use serde_json::json;
    use std::fs;

    #[tokio::test]
    #[serial_test::serial]
    async fn palette_sessions_match_raw_and_listed_ids_without_widening_the_list() {
        let home = SandboxHome::new();
        let root = home.path().join(".claude/projects/-work-probe");
        fs::create_dir_all(&root).unwrap();
        for id in ["one", "two"] {
            let line = json!({
                "type":"user", "uuid":id, "sessionId":format!("actual-{id}"),
                "timestamp":"2026-01-01T00:00:00Z",
                "message":{"role":"user","content":id}
            });
            fs::write(root.join(format!("{id}.jsonl")), line.to_string()).unwrap();
        }
        let query = |ids| {
            load_matching_provider_sessions(
                "claude".to_owned(),
                root.to_string_lossy().into_owned(),
                Some(true),
                ids,
            )
        };
        let all = query(None).await.unwrap();
        assert_eq!(all.len(), 2);
        let first = &all[0];
        assert_ne!(first.session_id, first.actual_session_id);
        for id in [&first.session_id, &first.actual_session_id] {
            let selected = query(Some(vec![id.clone(), id.clone()])).await.unwrap();
            assert_eq!(selected.len(), 1);
            assert_eq!(selected[0].file_path, first.file_path);
        }
        assert!(query(Some(vec![])).await.unwrap().is_empty());
        assert!(query(Some(vec!["../two.jsonl".to_string()]))
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn provider_scans_wait_for_a_free_slot_but_share_one_queue_deadline() {
        let slots = tokio::sync::Semaphore::new(1);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let held = scan_permit(&slots, deadline).await.unwrap();
        let mut queued = std::pin::pin!(scan_permit(&slots, deadline));
        assert!(futures::poll!(queued.as_mut()).is_pending());

        drop(held);
        let next = queued.await.unwrap();
        assert_eq!(slots.available_permits(), 0);
        // A stalled provider must not hold all remaining requests until
        // the underlying database's busy timeout.
        let expired = tokio::time::Instant::now();
        assert!(scan_permit(&slots, expired).await.is_none());
        drop(next);
        assert_eq!(slots.available_permits(), 1);
    }

    async fn search_at_limit_one(
        provider: &str,
        query: &str,
        filters: Option<Value>,
    ) -> ClaudeMessage {
        let mut hits = search_all_providers(
            None,
            query.to_owned(),
            Some(vec![provider.to_owned()]),
            None,
            filters,
            Some(1),
            None,
            Some(false),
            None,
        )
        .await
        .unwrap();
        assert_eq!(hits.len(), 1, "{provider} search returned {hits:?}");
        hits.pop().unwrap()
    }

    async fn scan_only(provider: &str) -> Vec<ClaudeProject> {
        scan_all_projects(
            None,
            Some(vec![provider.to_owned()]),
            None,
            Some(false),
            None,
        )
        .await
        .unwrap()
        .into_iter()
        .map(|listed| listed.project)
        .collect()
    }

    async fn listed_sessions(project: &ClaudeProject) -> Vec<ClaudeSession> {
        let page = load_provider_sessions_page(
            project.provider.clone().unwrap(),
            project.path.clone(),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(page.total, project.session_count);
        page.sessions
            .into_iter()
            .map(|listed| listed.session)
            .collect()
    }

    async fn assert_search_opens_session(
        project: &ClaudeProject,
        session: &ClaudeSession,
        query: &str,
    ) {
        let provider = project.provider.as_deref().unwrap();
        let unscoped = search_at_limit_one(provider, query, None).await;
        assert_ne!(
            unscoped.project_path.as_deref(),
            Some(project.path.as_str()),
            "fixture must place the desired hit beyond the unfiltered limit"
        );

        let by_project = search_at_limit_one(
            provider,
            query,
            Some(json!({"projectPaths": [project.path]})),
        )
        .await;
        assert_eq!(
            by_project.project_path.as_deref(),
            Some(project.path.as_str())
        );
        assert_eq!(
            by_project.project_name.as_deref(),
            Some(project.name.as_str())
        );
        assert!(
            by_project.session_id == session.session_id
                || by_project.session_id == session.actual_session_id,
            "the palette must resolve the hit to the listed session"
        );
        let by_session = search_at_limit_one(
            provider,
            query,
            Some(json!({"sessionIds": [session.session_id, session.actual_session_id]})),
        )
        .await;
        assert_eq!(by_session.project_path, by_project.project_path);
        assert_eq!(by_session.uuid, by_project.uuid);

        // The frontend opens the listed file_path, not the search message's id.
        let page = load_provider_messages_paginated(
            provider.to_owned(),
            session.file_path.clone(),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let loaded = page
            .messages
            .iter()
            .find(|m| m.uuid == by_project.uuid)
            .unwrap();
        assert_eq!(loaded.session_id, by_project.session_id);
        assert_eq!(loaded.content, by_project.content);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn aider_search_opens_the_listed_chat_at_its_index() {
        let home = SandboxHome::new();
        for (dir, history) in [
            ("client/app", "# aider chat started at 2025-01-01 10:00:00\n#### find me"),
            ("work/app#archive", "# aider chat started at 2025-01-01 10:00:00\n#### other chat\n# aider chat started at 2025-01-02 10:00:00\n#### find me in target\n"),
        ] {
            let root = home.path().join(dir);
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join(".aider.chat.history.md"), history).unwrap();
        }
        let projects = scan_only("aider").await;
        assert_eq!(projects.len(), 2);
        let target = projects.iter().find(|p| p.name == "app#archive").unwrap();
        let sessions = listed_sessions(target).await;
        assert_eq!(sessions.len(), 2);
        let target_session = &sessions[0];
        assert!(target_session.session_id.ends_with("#1"));
        assert_ne!(target_session.file_path, sessions[1].file_path);
        assert_search_opens_session(target, target_session, "find me").await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn cline_search_opens_tasks_without_a_working_directory_and_sdk_sessions() {
        use providers::cline::fixtures;

        let home = SandboxHome::new();
        let known = fixtures::write_extension_task(home.path(), "/work/known");
        let tasks = known.parent().unwrap().parent().unwrap();
        let unknown = tasks.join("task-2");
        fs::create_dir_all(&unknown).unwrap();
        fs::copy(&known, unknown.join("ui_messages.json")).unwrap();
        fs::write(
            tasks.parent().unwrap().join("state/taskHistory.json"),
            json!([
                {"id": "task-1", "cwdOnTaskInitialization": "/work/known"},
                {"id": "task-2"}
            ])
            .to_string(),
        )
        .unwrap();
        fixtures::write_sdk_session(home.path(), "/work/sdk");

        let projects = scan_only("cline").await;
        assert_eq!(projects.len(), 3);
        for name in ["unknown", "sdk"] {
            let target = projects.iter().find(|p| p.name == name).unwrap();
            let sessions = listed_sessions(target).await;
            assert_eq!(sessions.len(), 1);
            assert_eq!(sessions[0].project_name, name);
            assert_search_opens_session(target, &sessions[0], "hi").await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn crush_search_opens_sessions_recovered_from_messages() {
        let home = SandboxHome::new();
        for (name, has_sessions_table, has_message) in [
            ("a-other", true, true),
            ("b-empty-db", true, false),
            ("c-no-session-rows", true, true),
            ("d-no-sessions-table", false, true),
        ] {
            let root = home.path().join(name).join(".crush");
            fs::create_dir_all(&root).unwrap();
            let conn = rusqlite::Connection::open(root.join("crush.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
                                        role TEXT NOT NULL, parts TEXT NOT NULL, created_at INTEGER);",
            )
            .unwrap();
            if has_sessions_table {
                conn.execute_batch(
                    "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT, created_at INTEGER, updated_at INTEGER);",
                )
                .unwrap();
            }
            if name == "a-other" {
                conn.execute(
                    "INSERT INTO sessions VALUES (?1,'Decoy',1750000000,1750000100)",
                    [name],
                )
                .unwrap();
            }
            if has_message {
                conn.execute(
                    "INSERT INTO messages VALUES ('m1',?1,'user',?2,1750000000),
                                                 ('m2',?1,'assistant','[]',1750000001)",
                    [name, r#"[{"type":"text","data":{"text":"find me"}}]"#],
                )
                .unwrap();
            }
        }

        let projects = scan_only("crush").await;
        assert_eq!(projects.len(), 3);
        for name in ["c-no-session-rows", "d-no-sessions-table"] {
            let target = projects.iter().find(|p| p.name == name).unwrap();
            assert_eq!(target.message_count, 2);
            let sessions = listed_sessions(target).await;
            assert_eq!(sessions.len(), 1);
            assert_eq!(sessions[0].actual_session_id, name);
            assert_eq!(sessions[0].message_count, 2);
            assert_eq!(
                parse_rfc3339_utc(&sessions[0].first_message_time)
                    .unwrap()
                    .timestamp(),
                1_750_000_000,
            );
            assert_eq!(
                parse_rfc3339_utc(&sessions[0].last_message_time)
                    .unwrap()
                    .timestamp(),
                1_750_000_001,
            );
            assert_eq!(target.last_modified, sessions[0].last_modified);
            assert_search_opens_session(target, &sessions[0], "find me").await;
        }
    }

    /// A provider whose search caps before filtering (Gemini): a one-project
    /// search at limit 1 must return that project's hit, whichever project the
    /// unfiltered walk reaches first (#806).
    #[tokio::test]
    #[serial_test::serial]
    async fn capped_search_applies_project_scope_before_the_limit() {
        let home = SandboxHome::new();
        for (dir, id) in [("hash-a", "s-a"), ("hash-b", "s-b")] {
            let chats = home.path().join(".gemini/tmp").join(dir).join("chats");
            fs::create_dir_all(&chats).unwrap();
            let session = json!({
                "sessionId": id,
                "projectHash": dir,
                "lastUpdated": "2026-03-24T12:05:00Z",
                "messages": [{"id": "u1", "type": "user", "content": [{"text": "shared needle"}]}]
            });
            fs::write(chats.join("session-1.json"), session.to_string()).unwrap();
        }
        // A developer's `GEMINI_HOME` would otherwise replace the sandbox store.
        struct RestoreGeminiHome(Option<std::ffi::OsString>);
        impl Drop for RestoreGeminiHome {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var("GEMINI_HOME", value),
                    None => std::env::remove_var("GEMINI_HOME"),
                }
            }
        }
        let _gemini_home = RestoreGeminiHome(std::env::var_os("GEMINI_HOME"));
        std::env::set_var("GEMINI_HOME", home.path().join(".gemini"));
        let projects = scan_only("gemini").await;
        assert_eq!(projects.len(), 2);
        for project in &projects {
            let hit = search_at_limit_one(
                "gemini",
                "needle",
                Some(json!({"projectPaths": [project.path]})),
            )
            .await;
            assert_eq!(hit.project_path.as_deref(), Some(project.path.as_str()));
        }
    }

    #[tokio::test]
    async fn search_all_providers_honors_session_ids_for_claude() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let project_dir = temp_dir.path().join("projects").join("demo");
        std::fs::create_dir_all(&project_dir).unwrap();
        let line = |uuid: &str, session: &str, minute: u32| {
            format!(
                r#"{{"uuid":"{uuid}","sessionId":"{session}","timestamp":"2025-06-26T10:{minute:02}:00Z","type":"user","message":{{"role":"user","content":"sessionScopeProbe {uuid}"}}}}"#
            )
        };
        std::fs::write(
            project_dir.join("old.jsonl"),
            format!("{}\n", line("old-1", "old", 1)),
        )
        .unwrap();
        std::fs::write(
            project_dir.join("new.jsonl"),
            format!("{}\n{}\n", line("new-1", "new", 2), line("new-2", "new", 3)),
        )
        .unwrap();

        // The older session must survive a limit of 1 because scoping is
        // applied before truncation.
        let results = search_all_providers(
            Some(temp_dir.path().to_string_lossy().to_string()),
            "sessionScopeProbe".to_string(),
            Some(vec!["claude".to_string()]),
            None,
            Some(serde_json::json!({ "sessionIds": ["old"] })),
            Some(1),
            None,
            Some(false),
            None,
        )
        .await
        .unwrap();

        let ids: Vec<&str> = results.iter().map(|m| m.uuid.as_str()).collect();
        assert_eq!(ids, ["old-1"]);
        assert_eq!(results[0].provider.as_deref(), Some("claude"));
    }

    #[tokio::test]
    async fn load_provider_session_by_path_rejects_providers_without_a_lookup() {
        let result = load_provider_session_by_path(
            "codex".to_string(),
            "/tmp".to_string(),
            "/tmp/a.jsonl".to_string(),
            None,
        )
        .await;

        assert!(result.unwrap_err().contains("not supported"));
    }

    #[test]
    fn select_wsl_search_providers_separates_native_and_wsl_sources() {
        let active_providers = vec!["claude".to_string(), "codex".to_string()];
        let requested_wsl_providers = vec!["claude".to_string(), "codex".to_string()];

        assert_eq!(
            select_wsl_search_providers(&active_providers, Some(&requested_wsl_providers),),
            vec!["claude"]
        );
        assert_eq!(
            select_wsl_search_providers(&active_providers, None),
            vec!["claude"]
        );
        assert_eq!(
            select_wsl_search_providers(&active_providers, Some(&["codex".to_string()])),
            Vec::<String>::new()
        );
    }

    /// Create a normalized message value for merged tool output.
    fn make_message(message_type: &str, content: Value) -> ClaudeMessage {
        ClaudeMessage {
            uuid: format!("{message_type}-id"),
            session_id: "session-1".to_string(),
            timestamp: "2026-02-19T12:00:00Z".to_string(),
            message_type: message_type.to_string(),
            content: Some(content),
            role: Some(message_type.to_string()),
            provider: Some("claude".to_string()),
            ..Default::default()
        }
    }

    fn make_message_with_uuid(uuid: &str, message_type: &str, content: Value) -> ClaudeMessage {
        let mut msg = make_message(message_type, content);
        msg.uuid = uuid.to_string();
        msg
    }

    #[test]
    fn global_search_ranks_equivalent_instants_stably_before_unparseable_times() {
        let mut results = [
            ("bad-a", "x"),
            ("offset", "2026-01-01T09:00:00+09:00"),
            ("bad-b", "z"),
            ("utc", "2026-01-01T00:00:00Z"),
            ("new", "2026-01-01T00:00:01Z"),
        ]
        .map(|(id, time)| {
            let mut msg = make_message_with_uuid(id, "user", json!("Needle"));
            msg.timestamp = time.into();
            msg
        });
        rank_global_results(&mut results, "needle");
        assert_eq!(
            results.each_ref().map(|m| m.uuid.as_str()),
            ["new", "offset", "utc", "bad-b", "bad-a"]
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn parallel_scope_keeps_table_order_for_ties_and_filters_before_the_cap() {
        let home = SandboxHome::new();
        let log = concat!(
            r#"{"type":"session","id":"sid","version":3,"cwd":"/work/demo"}"#,
            "\n",
            r#"{"type":"message","id":"first","message":{"role":"user","content":"needle","timestamp":1747000000000}}"#,
            "\n",
            r#"{"type":"message","id":"next","parentId":"first","message":{"role":"assistant","content":[{"type":"text","text":"needle second"}],"timestamp":1747000002000}}"#,
            "\n"
        );
        for dir in [".omp", ".pi"] {
            let project = home.path().join(dir).join("agent/sessions/demo");
            fs::create_dir_all(&project).unwrap();
            fs::write(project.join("log.jsonl"), log).unwrap();
        }
        let search = |limit, filters| {
            search_all_providers(
                None,
                "needle".to_owned(),
                Some(vec!["ompi".into(), "pi".into(), "pi".into()]),
                None,
                Some(filters),
                Some(limit),
                None,
                Some(false),
                None,
            )
        };
        let both = search(2, json!({"messageType":"assistant"})).await.unwrap();
        assert_eq!(both.len(), 2);
        assert_eq!(both[0].provider.as_deref(), Some("pi"));
        assert_eq!(both[1].provider.as_deref(), Some("ompi"));
        assert!(both.iter().all(|m| m.message_type == "assistant"));
        let one = search(1, json!({"messageType":"assistant","sessionIds":["sid"]}))
            .await
            .unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].provider.as_deref(), Some("pi"));
        assert_eq!(one[0].parent_uuid, both[0].parent_uuid);
        assert_eq!(one[0].parent_uuid.as_deref(), Some("first"));
        assert!(search(2, json!({"sessionIds":["elsewhere"]}))
            .await
            .unwrap()
            .is_empty());
    }

    #[test]
    fn global_search_ranking_prefers_conversation_roles_over_tool_matches() {
        let mut user = make_message_with_uuid(
            "user-text",
            "user",
            serde_json::json!([{ "type": "text", "text": "wallpaper prompt" }]),
        );
        user.timestamp = "2026-02-19T10:00:00Z".to_string();

        let mut assistant = make_message_with_uuid(
            "assistant-text",
            "assistant",
            serde_json::json!([{ "type": "text", "text": "wallpaper answer" }]),
        );
        assistant.timestamp = "2026-02-19T11:00:00Z".to_string();

        let mut tool = make_message_with_uuid(
            "tool-match",
            "assistant",
            serde_json::json!([{
                "type": "tool_use",
                "name": "Bash",
                "input": { "command": "rg wallpaper" }
            }]),
        );
        tool.timestamp = "2026-02-19T12:00:00Z".to_string();

        let mut results = [tool, assistant, user];
        rank_global_results(&mut results, "wallpaper");

        assert_eq!(
            results
                .iter()
                .map(|message| message.uuid.as_str())
                .collect::<Vec<_>>(),
            vec!["user-text", "assistant-text", "tool-match"]
        );
    }

    #[test]
    fn paginate_chat_style_returns_newest_window_first() {
        let messages: Vec<ClaudeMessage> = (1..=5)
            .map(|i| {
                make_message_with_uuid(
                    &format!("uuid-{i}"),
                    "user",
                    serde_json::json!(format!("Message {i}")),
                )
            })
            .collect();

        // offset 0 → newest two, chronological order preserved
        let page = window::page(messages.clone().into(), 0, 2, false);
        assert_eq!(page.total_count, 5);
        assert_eq!(
            page.messages
                .iter()
                .map(|m| m.uuid.as_str())
                .collect::<Vec<_>>(),
            vec!["uuid-4", "uuid-5"]
        );
        assert!(page.has_more);
        assert_eq!(page.next_offset, 2);

        // walking backwards with next_offset
        let page2 = window::page(messages.clone().into(), page.next_offset, 2, false);
        assert_eq!(
            page2
                .messages
                .iter()
                .map(|m| m.uuid.as_str())
                .collect::<Vec<_>>(),
            vec!["uuid-2", "uuid-3"]
        );
        assert!(page2.has_more);

        // final partial page
        let page3 = window::page(messages.clone().into(), page2.next_offset, 2, false);
        assert_eq!(
            page3
                .messages
                .iter()
                .map(|m| m.uuid.as_str())
                .collect::<Vec<_>>(),
            vec!["uuid-1"]
        );
        assert!(!page3.has_more);
        assert_eq!(page3.next_offset, 5);

        // offset beyond the end → empty, no more
        let past_end = window::page(messages.into(), 10, 2, false);
        assert!(past_end.messages.is_empty());
        assert!(!past_end.has_more);
        assert_eq!(past_end.total_count, 5);
    }

    #[test]
    fn paginate_chat_style_empty_input() {
        let page = window::page(vec![].into(), 0, 100, false);
        assert!(page.messages.is_empty());
        assert_eq!(page.total_count, 0);
        assert!(!page.has_more);
        assert_eq!(page.next_offset, 0);
    }

    #[tokio::test]
    async fn load_provider_messages_paginated_claude_merges_within_window() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("session.jsonl");
        let content = concat!(
            r#"{"uuid":"uuid-a","sessionId":"s1","timestamp":"2025-06-26T10:00:00Z","type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"call_1","name":"Bash","input":{"command":"pwd"}}]}}"#,
            "\n",
            r#"{"uuid":"uuid-b","sessionId":"s1","timestamp":"2025-06-26T10:00:01Z","type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"ok"}]}}"#,
            "\n",
            r#"{"uuid":"uuid-c","sessionId":"s1","timestamp":"2025-06-26T10:00:02Z","type":"user","message":{"role":"user","content":"trailing question"}}"#,
            "\n",
        );
        std::fs::write(&file_path, content).unwrap();
        let path = file_path.to_string_lossy().to_string();

        // Full window: tool_result folds into the assistant message.
        let full =
            load_provider_messages_paginated("claude".into(), path.clone(), None, None, None)
                .await
                .unwrap();
        assert_eq!(full.total_count, 3); // pre-merge space
        assert_eq!(full.messages.len(), 2); // merged for display
        assert_eq!(full.messages[0].uuid, "uuid-a");
        assert!(full.messages[0]
            .content
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|arr| arr
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))));
        assert!(full
            .messages
            .iter()
            .all(|m| m.provider.as_deref() == Some("claude")));

        // Window that cuts between tool_use and tool_result: the orphan
        // tool_result stays a standalone message (boundary artifact).
        let window =
            load_provider_messages_paginated("claude".into(), path, Some(0), Some(2), None)
                .await
                .unwrap();
        assert_eq!(window.total_count, 3);
        assert_eq!(window.messages.len(), 2);
        assert_eq!(window.messages[0].uuid, "uuid-b");
        assert!(window.has_more);
        assert_eq!(window.next_offset, 2);
    }

    #[tokio::test]
    async fn get_provider_message_offset_claude_matches_pagination_space() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("session.jsonl");
        let mut content = String::new();
        for i in 1..=4 {
            content.push_str(&format!(
                r#"{{"uuid":"uuid-{i}","sessionId":"s1","timestamp":"2025-06-26T10:00:0{i}Z","type":"user","message":{{"role":"user","content":"m{i}"}}}}{}"#,
                "\n"
            ));
        }
        std::fs::write(&file_path, &content).unwrap();
        let path = file_path.to_string_lossy().to_string();

        let offset =
            get_provider_message_offset("claude".into(), path.clone(), "uuid-2".into(), None)
                .await
                .unwrap();
        assert_eq!(offset, Some(2));

        // limit = offset + 1 loads a window containing the target
        let page = load_provider_messages_paginated(
            "claude".into(),
            path.clone(),
            Some(0),
            Some(offset.unwrap() + 1),
            None,
        )
        .await
        .unwrap();
        assert!(page.messages.iter().any(|m| m.uuid == "uuid-2"));

        let missing = get_provider_message_offset("claude".into(), path, "nope".into(), None)
            .await
            .unwrap();
        assert_eq!(missing, None);
    }

    #[test]
    fn select_wsl_vscode_base_prefers_stable_but_preserves_fallback() {
        let insiders_only = vec![(
            PathBuf::from(r"\\wsl.localhost\Ubuntu\home\me\.vscode-server-insiders\data\User"),
            "VS Code Insiders Server",
        )];
        assert_eq!(select_wsl_vscode_base_index(&insiders_only), Some(0));

        let all_roots = vec![
            (
                PathBuf::from(r"\\wsl.localhost\Ubuntu\home\me\.vscode-server-insiders\data\User"),
                "VS Code Insiders Server",
            ),
            (
                PathBuf::from(r"\\wsl.localhost\Ubuntu\home\me\.vscode-server\data\User"),
                "VS Code Server",
            ),
        ];
        assert_eq!(select_wsl_vscode_base_index(&all_roots), Some(1));
        assert_eq!(select_wsl_vscode_base_index(&[]), None);
    }

    #[test]
    fn merging_without_results_reuses_the_original_message_buffer() {
        let messages = vec![
            make_message("user", json!("first")),
            make_message("assistant", json!([{"type": "text", "text": "reply"}])),
            make_message_with_uuid("second", "user", json!([{"type": "text", "text": "next"}])),
            make_message_with_uuid(
                "pending",
                "assistant",
                json!([{"type": "tool_use", "name": "Read", "id": "unfinished"}]),
            ),
        ];
        let buffer = messages.as_ptr();
        let merged = merge_tool_execution_messages(messages);
        assert_eq!(merged.len(), 4);
        assert_eq!(merged[3].uuid, "pending");
        assert_eq!(merged.as_ptr(), buffer);
    }

    #[test]
    /// Merge a tool result message into the previous tool-use message when possible.
    fn merge_tool_result_into_previous_tool_use_message() {
        let tool_use = make_message(
            "assistant",
            serde_json::json!([{
                "type": "tool_use",
                "id": "call_123",
                "name": "Bash",
                "input": { "command": "pwd" }
            }]),
        );
        let tool_result = make_message(
            "user",
            serde_json::json!([{
                "type": "tool_result",
                "tool_use_id": "call_123",
                "content": "ok"
            }]),
        );

        let merged = merge_tool_execution_messages(vec![tool_use, tool_result]);
        assert_eq!(merged.len(), 1);
        let arr = merged[0]
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("merged content should be array");
        assert_eq!(arr.len(), 2);
        assert_eq!(
            arr[1].get("type").and_then(Value::as_str),
            Some("tool_result")
        );
    }

    #[test]
    /// Split and merge multiple tool results from a single provider message.
    fn merge_multiple_tool_results_from_single_message() {
        let tool_use = make_message(
            "assistant",
            serde_json::json!([
                {
                    "type": "tool_use",
                    "id": "call_1",
                    "name": "Bash",
                    "input": { "command": "pwd" }
                },
                {
                    "type": "tool_use",
                    "id": "call_2",
                    "name": "Bash",
                    "input": { "command": "ls" }
                }
            ]),
        );
        let tool_result = make_message(
            "user",
            serde_json::json!([
                {
                    "type": "tool_result",
                    "tool_use_id": "call_1",
                    "content": "ok-1"
                },
                {
                    "type": "tool_result",
                    "tool_use_id": "call_2",
                    "content": "ok-2"
                }
            ]),
        );

        let merged = merge_tool_execution_messages(vec![tool_use, tool_result]);
        assert_eq!(merged.len(), 1);
        let arr = merged[0]
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("merged content should be array");
        assert_eq!(arr.len(), 4);
    }

    #[test]
    /// Verify partial merging preserves unmerged and non-tool content.
    fn partial_merge_preserves_unmerged_and_non_tool_content() {
        let tool_use = make_message(
            "assistant",
            serde_json::json!([{
                "type": "tool_use",
                "id": "call_1",
                "name": "Bash",
                "input": { "command": "pwd" }
            }]),
        );
        let mixed_user = make_message(
            "user",
            serde_json::json!([
                { "type": "text", "text": "prefix" },
                { "type": "tool_result", "tool_use_id": "call_1", "content": "ok-1" },
                { "type": "tool_result", "tool_use_id": "missing_call", "content": "keep-me" },
                { "type": "text", "text": "suffix" }
            ]),
        );

        let merged = merge_tool_execution_messages(vec![tool_use, mixed_user]);
        assert_eq!(merged.len(), 2);

        let assistant_blocks = merged[0]
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("assistant blocks should be array");
        assert_eq!(assistant_blocks.len(), 2);
        assert_eq!(
            assistant_blocks[1]
                .get("tool_use_id")
                .and_then(Value::as_str),
            Some("call_1")
        );

        let remaining_user_blocks = merged[1]
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("remaining user blocks should be array");
        assert_eq!(remaining_user_blocks.len(), 3);
        assert_eq!(
            remaining_user_blocks[0].get("type").and_then(Value::as_str),
            Some("text")
        );
        assert_eq!(
            remaining_user_blocks[1]
                .get("tool_use_id")
                .and_then(Value::as_str),
            Some("missing_call")
        );
        assert_eq!(
            remaining_user_blocks[2].get("type").and_then(Value::as_str),
            Some("text")
        );
    }

    /// The viewer opens a Cline session by the file it lists (#707), in
    /// both stores, through both the paged and the full load.
    #[tokio::test]
    #[serial_test::serial]
    async fn cline_sessions_open_by_the_file_they_list() {
        use crate::providers::cline::fixtures;
        let home = crate::test_utils::SandboxHome::new();
        let files = [
            fixtures::write_extension_task(home.path(), "/work/app"),
            fixtures::write_sdk_session(home.path(), "/work/app"),
        ];

        for file in files {
            let path = file.to_string_lossy().to_string();
            let page =
                load_provider_messages_paginated("cline".into(), path.clone(), None, None, None)
                    .await
                    .unwrap_or_else(|e| panic!("{path}: {e}"));
            assert_eq!(page.total_count, 2, "{path}");
            let full = load_provider_messages("cline".into(), path.clone())
                .await
                .unwrap_or_else(|e| panic!("{path}: {e}"));
            assert_eq!(full.len(), 2, "{path}");
        }
    }
}
