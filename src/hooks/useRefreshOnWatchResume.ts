import { useEffect, useRef } from "react";
import { api } from "@/services/api";
import { isTauri } from "@/utils/platform";
import { useAppStore } from "@/store/useAppStore";

/**
 * Bring the open session up to date when file watching resumes (#828).
 *
 * With desktop live refresh off (#820) the backend runs no watcher, so a
 * session file written meanwhile sends no event. When watching resumes, the
 * open session and its project's session list are refreshed once, through
 * the same path a watcher event takes (`triggerSessionRefresh`: its quiet
 * delay, and its deferral while the reader is scrolled up). Each window runs
 * this for its own selection, since the setting is shared.
 */
export function useRefreshOnWatchResume(watching: boolean): void {
  const wasWatching = useRef(watching);

  // Keep a quiet desktop session eligible for reconciliation. Publish changes
  // to the selected key only, without re-rendering the app or polling the IPC.
  useEffect(() => {
    if (!watching || !isTauri()) return;

    let last: string | null | undefined;
    const select = (sessionPath: string | null) => {
      if (last === sessionPath) return;
      last = sessionPath;
      void api<void>("set_window_session", { sessionPath }).catch((error) => {
        console.warn("Failed to update the watched session", error);
      });
    };
    select(useAppStore.getState().selectedSession?.file_path ?? null);
    const unsubscribe = useAppStore.subscribe((state) => select(state.selectedSession?.file_path ?? null));
    return () => {
      unsubscribe();
      select(null);
    };
  }, [watching]);

  useEffect(() => {
    const resumed = watching && !wasWatching.current;
    wasWatching.current = watching;
    if (!watching) return;
    if (resumed) {
      const { selectedProject, selectedSession, triggerSessionRefresh } = useAppStore.getState();
      if (selectedProject && selectedSession) {
        void triggerSessionRefresh(selectedProject.path, selectedSession.file_path);
      }
    }
    return () => useAppStore.getState().cancelPendingWatcherRefreshes();
  }, [watching]);
}
