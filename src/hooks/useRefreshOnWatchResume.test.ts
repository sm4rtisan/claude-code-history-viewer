/**
 * Turning live refresh back on (#828) refreshes the open session once,
 * through the watcher's own refresh, and only on that transition.
 */
import * as service from "@/services/api";
import * as platform from "@/utils/platform";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { renderHook } from "@testing-library/react";
import type { ClaudeProject, ClaudeSession } from "@/types";
import { useAppStore } from "@/store/useAppStore";
import { useRefreshOnWatchResume } from "./useRefreshOnWatchResume";

const PROJECT = { path: "/p/alpha" } as unknown as ClaudeProject;
const SESSION = { file_path: "/p/alpha/s1.jsonl" } as unknown as ClaudeSession;

const pristine = useAppStore.getState();
const triggerSessionRefresh = vi.fn(async () => {});

function renderWatching(watching: boolean) {
  return renderHook(({ on }) => useRefreshOnWatchResume(on), {
    initialProps: { on: watching },
  });
}

beforeEach(() => {
  useAppStore.setState(pristine, true);
  useAppStore.setState({
    selectedProject: PROJECT,
    selectedSession: SESSION,
    triggerSessionRefresh,
  });
  triggerSessionRefresh.mockClear();
});

afterEach(() => vi.restoreAllMocks());

describe("useRefreshOnWatchResume", () => {
  it("tracks only changes to this desktop window's selection and releases it on stop", () => {
    vi.spyOn(platform, "isTauri").mockReturnValue(true);
    const call = vi.spyOn(service, "api").mockResolvedValue(undefined);
    const { rerender, unmount } = renderWatching(false);
    expect(call).not.toHaveBeenCalled();
    rerender({ on: true });
    expect(call).toHaveBeenCalledWith("set_window_session", { sessionPath: SESSION.file_path });
    useAppStore.setState({ selectedSession: { ...SESSION, message_count: 100 } });
    expect(call).toHaveBeenCalledTimes(1);
    useAppStore.setState({ selectedSession: { ...SESSION, file_path: "zed://p#other" } });
    expect(call).toHaveBeenLastCalledWith("set_window_session", { sessionPath: "zed://p#other" });
    rerender({ on: false });
    expect(call).toHaveBeenLastCalledWith("set_window_session", { sessionPath: null });
    useAppStore.setState({ selectedSession: SESSION });
    expect(call).toHaveBeenCalledTimes(3);
    rerender({ on: true });
    expect(call).toHaveBeenCalledTimes(4);
    useAppStore.setState({ selectedSession: null });
    expect(call).toHaveBeenLastCalledWith("set_window_session", { sessionPath: null });
    unmount();
    expect(call).toHaveBeenCalledTimes(5);
  });

  it("does not send a desktop selection from a browser", () => {
    vi.spyOn(platform, "isTauri").mockReturnValue(false);
    const call = vi.spyOn(service, "api").mockResolvedValue(undefined);
    const { unmount } = renderWatching(true);
    useAppStore.setState({ selectedSession: null });
    unmount();
    expect(call).not.toHaveBeenCalled();
  });

  it("refreshes the open session when watching resumes", () => {
    const { rerender } = renderWatching(false);
    expect(triggerSessionRefresh).not.toHaveBeenCalled();

    rerender({ on: true });
    expect(triggerSessionRefresh).toHaveBeenCalledTimes(1);
    expect(triggerSessionRefresh).toHaveBeenCalledWith(PROJECT.path, SESSION.file_path);

    rerender({ on: true });
    expect(triggerSessionRefresh).toHaveBeenCalledTimes(1);
  });

  it("does nothing at launch or when watching stops", () => {
    const { rerender } = renderWatching(true);
    rerender({ on: false });
    expect(triggerSessionRefresh).not.toHaveBeenCalled();
  });

  it.each(["project", "session", "deferred"])(
    "drops pending %s work when live refresh stops and reloads once on resume",
    async (phase) => {
      vi.useFakeTimers();
      const session = { ...SESSION, file_path: SESSION.file_path + phase };
      const reloadProjectSessions = vi.fn(async () => {});
      const reloadCurrent = vi.fn(async () => {});
      useAppStore.setState({
        selectedSession: session,
        triggerSessionRefresh: pristine.triggerSessionRefresh,
        reloadProjectSessions,
        reloadCurrent,
      });
      const { rerender, unmount } = renderWatching(true);
      try {
        const state = useAppStore.getState();
        await state.triggerSessionRefresh(PROJECT.path, session.file_path);
        if (phase === "deferred") state.setActiveSessionNearBottom(false);
        await vi.advanceTimersByTimeAsync(phase === "project" ? 150 : 400);
        const alreadyStarted = phase === "project" ? 0 : 1;
        expect(reloadProjectSessions).toHaveBeenCalledTimes(alreadyStarted);
        rerender({ on: false });
        state.setActiveSessionNearBottom(true);
        await vi.advanceTimersByTimeAsync(6000);
        expect(reloadProjectSessions).toHaveBeenCalledTimes(alreadyStarted);
        expect(reloadCurrent).not.toHaveBeenCalled();

        rerender({ on: true });
        await vi.advanceTimersByTimeAsync(1500);
        expect(reloadProjectSessions).toHaveBeenCalledTimes(alreadyStarted + 1);
        expect(reloadCurrent).toHaveBeenCalledExactlyOnceWith("watcher");
      } finally {
        unmount();
        vi.useRealTimers();
      }
    }
  );

  it("does not let an in-flight reload queue another one after stopping", async () => {
    vi.useFakeTimers();
    let finish!: () => void;
    const inFlight = new Promise<void>((resolve) => { finish = resolve; });
    const reloadCurrent = vi.fn(() => inFlight);
    const session = { ...SESSION, file_path: SESSION.file_path + "-pending" };
    useAppStore.setState({
      selectedSession: session,
      triggerSessionRefresh: pristine.triggerSessionRefresh,
      reloadProjectSessions: vi.fn(async () => {}),
      reloadCurrent,
    });
    const { rerender, unmount } = renderWatching(true);
    try {
      const request = () => pristine.triggerSessionRefresh(PROJECT.path, session.file_path);
      await request();
      await vi.advanceTimersByTimeAsync(1500);
      expect(reloadCurrent).toHaveBeenCalledTimes(1);
      await request();
      rerender({ on: false });
      finish();
      await vi.advanceTimersByTimeAsync(6000);
      expect(reloadCurrent).toHaveBeenCalledTimes(1);
    } finally {
      finish();
      unmount();
      vi.useRealTimers();
    }
  });

  it("does nothing without an open session", () => {
    useAppStore.setState({ selectedSession: null });
    const { rerender } = renderWatching(false);
    rerender({ on: true });
    expect(triggerSessionRefresh).not.toHaveBeenCalled();
  });
});
