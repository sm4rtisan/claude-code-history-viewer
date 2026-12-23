/**
 * Watcher Slice
 *
 * Manages file watcher state and triggers data refresh.
 */

import type { StateCreator } from "zustand";
import type { FullAppStore } from "./types";
import { ownWork } from "@/navigation/ownership";
import { toast } from "sonner";
import i18n from "../../i18n";
import { errorDetail } from "@/utils/errorDetail";

// ============================================================================
// State Interface
// ============================================================================

export interface WatcherSliceState {
  watcherEnabled: boolean;
  lastUpdateTime: Record<string, number>; // projectPath -> timestamp
  activeSessionNearBottom: boolean;
}

export interface WatcherSliceActions {
  setWatcherEnabled: (enabled: boolean) => void;
  cancelPendingWatcherRefreshes: () => void;
  captureDeferredRefresh: (sessionPath: string) => (() => void) | undefined;
  markProjectUpdated: (projectPath: string) => void;
  triggerProjectRefresh: (projectPath: string) => Promise<void>;
  triggerSessionRefresh: (
    projectPath: string,
    sessionPath: string,
    journalAgeMs?: number
  ) => Promise<void>;
  setActiveSessionNearBottom: (nearBottom: boolean) => void;
}

export type WatcherSlice = WatcherSliceState & WatcherSliceActions;

// ============================================================================
// Initial State
// ============================================================================

const initialWatcherState: WatcherSliceState = {
  watcherEnabled: true,
  lastUpdateTime: {},
  activeSessionNearBottom: true,
};

const PROJECT_UPDATE_DEBOUNCE_MS = 250;
// A WAL can grow before commit. Group two 500 ms native event intervals,
// counting time the observed write has already spent waiting for delivery.
const JOURNAL_WINDOW_MS = 1000;
const SESSION_REFRESH_QUIET_MS = 1500;
const SESSION_REFRESH_MIN_INTERVAL_MS = 5000;

/**
 * DB-backed providers (OpenCode's SQLite store) cannot attribute a write to a
 * single project/session at the filesystem level, so the watcher emits a
 * wildcard such as `opencode://*` meaning "refresh all OpenCode data"
 * (`src-tauri/src/commands/watcher.rs`). Strict-equality matching against the
 * selection discarded every one of those events (#566), so resolve a wildcard
 * to the current selection when it falls under the same prefix.
 */
const resolveWildcard = (
  pattern: string,
  selected: string | undefined
): string => {
  if (!pattern.endsWith("/*")) {
    return pattern;
  }
  const prefix = pattern.slice(0, -1);
  return selected && selected.startsWith(prefix) ? selected : pattern;
};

// ============================================================================
// Slice Creator
// ============================================================================

export const createWatcherSlice: StateCreator<
  FullAppStore,
  [],
  [],
  WatcherSlice
> = (set, get) => {
  const projectUpdateTimers = new Map<string, ReturnType<typeof setTimeout>>();
  const sessionRefreshTimers = new Map<string, ReturnType<typeof setTimeout>>();
  const sessionRefreshInFlight = new Set<string>();
  const queuedSessionRefreshes = new Set<string>();
  const deferredSessionRefreshes = new Map<string, symbol>();
  const lastSessionRefreshAt = new Map<string, number>();
  let watchGeneration = 0;

  // A native subscription can stop after it has already queued work in
  // this window. Let running reads finish, but don't start another one.
  const cancelPendingWatcherRefreshes = () => {
    watchGeneration++;
    projectUpdateTimers.forEach((timer) => clearTimeout(timer));
    projectUpdateTimers.clear();
    sessionRefreshTimers.forEach((timer) => clearTimeout(timer));
    sessionRefreshTimers.clear();
    queuedSessionRefreshes.clear();
    deferredSessionRefreshes.clear();
    lastSessionRefreshAt.clear();
  };

  const scheduleProjectUpdated = (projectPath: string, delay: number) => {
    if (projectUpdateTimers.has(projectPath)) {
      return;
    }

    const timer = setTimeout(() => {
      projectUpdateTimers.delete(projectPath);
      // Reload the project's session list (not just a timestamp) so that a
      // newly-created session file — e.g. a Claude Code auto-continuation —
      // shows up, and superseded-chain-predecessor filtering on the backend
      // re-runs with the new file present. `triggerProjectRefresh` is a
      // no-op beyond marking the timestamp when `projectPath` isn't the
      // currently selected project, so this is safe to call unconditionally.
      void get().triggerProjectRefresh(projectPath);
    }, delay);

    projectUpdateTimers.set(projectPath, timer);
  };

  const clearSessionRefreshTimers = (sessionPath: string) => {
    const quietTimer = sessionRefreshTimers.get(sessionPath);
    if (quietTimer) {
      clearTimeout(quietTimer);
      sessionRefreshTimers.delete(sessionPath);
    }
  };

  /**
   * A refresh's failure is feedback: only while it still owns the place, and
   * as a notification - the place is one tab's, so never the app's error
   * screen. (A session or project that is gone is the tab's own notice,
   * raised by the loaders themselves.)
   */
  const reportRefreshError = (owns: () => boolean, error: unknown) => {
    if (!owns()) return;
    toast.error(i18n.t("error.refreshFailed", { detail: errorDetail(error) }));
  };

  const flushSessionRefresh = async (sessionPath: string) => {
    clearSessionRefreshTimers(sessionPath);
    if (!queuedSessionRefreshes.delete(sessionPath)) return;
    const owner = ownWork(get, { context: { sessionPath } });
    try {
      await runSessionRefresh(sessionPath);
    } catch (error) {
      reportRefreshError(owner.ownsFeedback, error);
    }
  };

  const scheduleSessionRefresh = (sessionPath: string) => {
    const selectedSession = get().selectedSession;
    if (!selectedSession || selectedSession.file_path !== sessionPath) {
      return Promise.resolve();
    }

    if (get().messages.length > 0 && !get().activeSessionNearBottom) {
      deferredSessionRefreshes.set(sessionPath, Symbol());
      clearSessionRefreshTimers(sessionPath);
      return Promise.resolve();
    }

    queuedSessionRefreshes.add(sessionPath);
    if (sessionRefreshInFlight.has(sessionPath)) {
      return Promise.resolve();
    }

    const existingQuietTimer = sessionRefreshTimers.get(sessionPath);
    if (existingQuietTimer) {
      clearTimeout(existingQuietTimer);
    }

    const elapsedSinceLastRefresh =
      Date.now() - (lastSessionRefreshAt.get(sessionPath) ?? 0);
    const delay = Math.max(
      SESSION_REFRESH_QUIET_MS,
      SESSION_REFRESH_MIN_INTERVAL_MS - elapsedSinceLastRefresh
    );

    const quietTimer = setTimeout(() => {
      void (async () => {
        const owner = ownWork(get, { context: { sessionPath } });
        try {
          await flushSessionRefresh(sessionPath);
        } catch (error) {
          reportRefreshError(owner.ownsFeedback, error);
        }
      })();
    }, delay);
    sessionRefreshTimers.set(sessionPath, quietTimer);

    return Promise.resolve();
  };

  const runSessionRefresh = async (sessionPath: string) => {
    if (sessionRefreshInFlight.has(sessionPath)) {
      queuedSessionRefreshes.add(sessionPath);
      return;
    }

    const selectedSession = get().selectedSession;
    if (!selectedSession || selectedSession.file_path !== sessionPath) {
      return;
    }

    sessionRefreshInFlight.add(sessionPath);
    const generation = watchGeneration;
    const owner = ownWork(get, { context: { sessionPath } });

    try {
      await get().reloadCurrent("watcher");
    } catch (error) {
      reportRefreshError(owner.ownsFeedback, error);
    } finally {
      if (generation === watchGeneration) {
        const now = Date.now();
        // Only the last five seconds can delay another read. Do not keep
        // every active transcript path for the lifetime of the window.
        for (const [path, time] of lastSessionRefreshAt) {
          if (now - time >= SESSION_REFRESH_MIN_INTERVAL_MS) lastSessionRefreshAt.delete(path);
        }
        lastSessionRefreshAt.set(sessionPath, now);
      }
      sessionRefreshInFlight.delete(sessionPath);

      if (queuedSessionRefreshes.delete(sessionPath)) {
        void scheduleSessionRefresh(sessionPath);
      }
    }
  };

  return {
    ...initialWatcherState,

    cancelPendingWatcherRefreshes,

    // A jump that reads the newest window can do the deferred refresh itself.
    // Acknowledge only the event seen before the read. A later write (even
    // to the same path) still needs its own refresh when the view settles.
    captureDeferredRefresh: (sessionPath) => {
      const pending = deferredSessionRefreshes.get(sessionPath);
      if (!pending) return;
      return () => {
        if (deferredSessionRefreshes.get(sessionPath) === pending) {
          deferredSessionRefreshes.delete(sessionPath);
        }
      };
    },

    setWatcherEnabled: (enabled) => {
      if (!enabled) cancelPendingWatcherRefreshes();
      set({ watcherEnabled: enabled });
    },

    setActiveSessionNearBottom: (nearBottom) => {
      if (get().activeSessionNearBottom === nearBottom) {
        return;
      }

      set({ activeSessionNearBottom: nearBottom });

      const selectedSession = get().selectedSession;
      if (!selectedSession) {
        return;
      }

      const sessionPath = selectedSession.file_path;

      if (!nearBottom) {
        if (queuedSessionRefreshes.delete(sessionPath)) {
          deferredSessionRefreshes.set(sessionPath, Symbol());
        }
        clearSessionRefreshTimers(sessionPath);
        return;
      }

      if (deferredSessionRefreshes.delete(sessionPath)) {
        void scheduleSessionRefresh(sessionPath);
      }
    },

    markProjectUpdated: (projectPath) =>
      set((state) => ({
        lastUpdateTime: {
          ...state.lastUpdateTime,
          [projectPath]: Date.now(),
        },
      })),

    triggerProjectRefresh: async (projectPath) => {
      const owner = ownWork(get, { context: { projectPath } });
      try {
        const { selectedProject, reloadProjectSessions } = get();

        // A session file changed, so the Edits screen's rows for this project
        // describe the state before that write. The reload below refreshes
        // the session list but never touches them, so without this the next
        // visit would serve pre-edit rows for as long as the project stays
        // selected, with the header refresh button the only way out.
        get().invalidateRecentEdits(projectPath);

        // Reload the selected project's sessions, keeping the open session
        // open. This used to call `selectProject`, which nulls
        // `selectedSession` because it is written for "the user picked a
        // different project" — so every write to an open session's JSONL
        // dropped the app to the empty state (#508).
        if (selectedProject && selectedProject.path === projectPath) {
          await reloadProjectSessions(selectedProject);
        }
      } catch (error) {
        reportRefreshError(owner.ownsFeedback, error);
      } finally {
        // Always mark as updated regardless of success/failure
        get().markProjectUpdated(projectPath);
      }
    },

    triggerSessionRefresh: async (projectPath, sessionPath, journalAgeMs) => {
      const { selectedProject, selectedSession, watcherEnabled } = get();
      if (!watcherEnabled) return;
      // A source-only notification has no project key. Other windows
      // and sessions the user has already left must not start a refresh.
      if (!projectPath && (!selectedProject || selectedSession?.file_path !== sessionPath)) return;
      // A transcript's directory can differ from its logical project
      // (e.g. Qwen groups encoded directories by cwd). An exact file match
      // identifies the open project without parsing the log on every write.
      const project = selectedProject && selectedSession?.file_path === sessionPath
        ? selectedProject.path
        : resolveWildcard(projectPath, selectedProject?.path);
      // Trae stores every thread of one workspace in state.vscdb. Its
      // event carries the workspace key and sessions append "#<thread>".
      const currentPath = selectedSession?.file_path;
      const workspaceWrite = sessionPath === projectPath && projectPath.startsWith("trae://") &&
        selectedProject?.path === projectPath && currentPath !== undefined && currentPath.startsWith(projectPath + "#");
      const session = workspaceWrite ? currentPath : resolveWildcard(sessionPath, currentPath);
      // A late filesystem notification or the periodic check may arrive
      // after the whole window. Neither should delay a quiet store further.
      const remaining = session === currentPath && journalAgeMs != null && journalAgeMs >= 0
        ? Math.max(0, JOURNAL_WINDOW_MS - journalAgeMs) : 0;
      // Only a new notification dirties the project. The first sets a fixed
      // deadline so sustained writes cannot starve sidebar updates.
      scheduleProjectUpdated(project, PROJECT_UPDATE_DEBOUNCE_MS + remaining);
      return scheduleSessionRefresh(session);
    },
  };
};
