//! #516. The heavy read commands were declared `async` while doing entirely
//! synchronous work — `WalkDir`, then mmap and a line scan of every JSONL file
//! — so the async runtime was held for the length of a scan. On a large project
//! that was a visible stall, and under `--serve` a remote caller chose when it
//! happened.
//!
//! An empty folder can be scanned before the first poll of the join handle,
//! even on a current-thread test runtime. Hold the only Tauri blocking worker
//! while polling each command once, then release it and drain the work. This
//! also makes the synchronous control reliable on a fast filesystem.

use std::future::{poll_fn, Future};
use std::sync::{mpsc, LazyLock};
use std::task::Poll;

use claude_code_history_viewer_lib::commands;

// Only this integration test executable shares the single-worker runtime.
// Other tests and the production app keep the default Tauri pool.
static WORKERS: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    tauri::async_runtime::set(runtime.handle().clone());
    runtime
});

async fn waits_for_worker(f: impl Future) -> bool {
    LazyLock::force(&WORKERS);
    let (started, running) = tokio::sync::oneshot::channel();
    let (release, wait) = mpsc::channel::<()>();
    let guard = tauri::async_runtime::spawn_blocking(move || {
        let _ = started.send(());
        let _ = wait.recv();
    });
    running.await.unwrap();

    let mut f = std::pin::pin!(f);
    let pending = poll_fn(|cx| Poll::Ready(f.as_mut().poll(cx).is_pending())).await;
    drop(release);
    guard.await.unwrap();
    if pending {
        let _ = f.await;
    }
    pending
}

/// A path that exists but holds nothing. The commands still take their full
/// path through `spawn_blocking`; the assertion is about where the work runs,
/// not how much of it there is.
fn empty_root() -> tempfile::TempDir {
    tempfile::TempDir::new().expect("temp dir")
}

#[tokio::test]
async fn get_recent_edits_leaves_the_runtime_free() {
    let root = empty_root();
    let path = root.path().to_string_lossy().to_string();

    assert!(
        waits_for_worker(commands::session::get_recent_edits(
            path, None, None, None, None
        ))
        .await,
        "get_recent_edits held the runtime thread for the whole scan"
    );
}

#[tokio::test]
async fn scan_projects_leaves_the_runtime_free() {
    let root = empty_root();
    let path = root.path().to_string_lossy().to_string();

    assert!(
        waits_for_worker(commands::project::scan_projects(path)).await,
        "scan_projects held the runtime thread for the whole scan"
    );
}

#[tokio::test]
async fn load_project_sessions_page_leaves_the_runtime_free() {
    let root = empty_root();
    let path = root.path().to_string_lossy().to_string();

    assert!(
        waits_for_worker(commands::session::load_project_sessions_page(
            path, None, None, None
        ))
        .await,
        "load_project_sessions_page held the runtime thread for the whole load"
    );
}

#[tokio::test]
async fn load_project_sessions_leaves_the_runtime_free() {
    let root = empty_root();
    let path = root.path().to_string_lossy().to_string();

    assert!(
        waits_for_worker(commands::session::load_project_sessions(path, None)).await,
        "load_project_sessions held the runtime thread for the whole load"
    );
}

#[tokio::test]
async fn search_messages_leaves_the_runtime_free() {
    let root = empty_root();
    let path = root.path().to_string_lossy().to_string();

    assert!(
        waits_for_worker(commands::session::search_messages(
            path,
            "needle".to_string(),
            serde_json::json!({}),
            None,
        ))
        .await,
        "search_messages held the runtime thread for the whole search"
    );
}

#[tokio::test]
async fn get_conversation_branches_leaves_the_runtime_free() {
    let root = empty_root();
    let path = root.path().join("session.jsonl");
    std::fs::write(&path, "").expect("empty session");

    assert!(
        waits_for_worker(commands::multi_provider::get_conversation_branches(
            "claude".to_string(),
            path.to_string_lossy().to_string(),
        ))
        .await,
        "get_conversation_branches held the runtime thread for the whole file scan"
    );
}

#[tokio::test]
async fn opening_and_searching_a_page_leave_the_runtime_free() {
    let root = empty_root();
    let path = root.path().join("session.jsonl");
    std::fs::write(&path, "").expect("empty session");
    let path = path.to_string_lossy().to_string();

    assert!(
        waits_for_worker(commands::multi_provider::load_provider_messages_paginated(
            "claude".into(),
            path.clone(),
            None,
            Some(200),
            None,
        ))
        .await,
        "message pagination blocked the runtime"
    );
    assert!(
        waits_for_worker(commands::session::search_session_messages(
            "claude".into(),
            path.clone(),
            "needle".into(),
            None,
            None,
            None,
            None,
        ))
        .await,
        "in-session search blocked the runtime"
    );
    assert!(
        waits_for_worker(commands::multi_provider::get_provider_message_offset(
            "claude".into(),
            path,
            "message-id".into(),
            None,
        ))
        .await,
        "result navigation blocked the runtime"
    );
}

#[tokio::test]
async fn global_stats_leave_the_runtime_free() {
    let root = empty_root();
    assert!(
        waits_for_worker(commands::stats::get_global_stats_summary(
            root.path().to_string_lossy().to_string(),
            Some(vec!["claude".into()]),
            None,
            None,
            None,
            None,
        ))
        .await,
        "global statistics blocked the runtime"
    );
}

/// The control. `get_claude_folder_path` is deliberately *not* offloaded — two
/// stat calls on the home directory, where a task spawn would cost more than it
/// saves. If someone later wraps it, this test says so rather than letting the
/// pattern spread by habit.
#[tokio::test]
async fn trivial_commands_are_deliberately_not_offloaded() {
    assert!(
        !waits_for_worker(commands::project::get_claude_folder_path()).await,
        "get_claude_folder_path is now offloading; either that is deliberate \
         (update this test and say why) or the pattern was applied by habit"
    );
}
