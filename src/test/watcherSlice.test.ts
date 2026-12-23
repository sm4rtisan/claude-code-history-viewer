import { afterEach, beforeEach, describe, expect, it, vi, type Mock } from "vitest";
import { create } from "zustand";
import {
  createWatcherSlice,
  type WatcherSlice,
} from "../store/slices/watcherSlice";
import type { ClaudeSession } from "../types";

const toastMock = vi.hoisted(() => ({ error: vi.fn() }));
vi.mock("sonner", () => ({ toast: toastMock }));

const flushMicrotasks = async () => {
  await Promise.resolve();
  await Promise.resolve();
};

const selectedSession: ClaudeSession = {
  session_id: "session-id",
  actual_session_id: "actual-session-id",
  file_path: "/tmp/session.jsonl",
  project_name: "project",
  message_count: 1,
  first_message_time: "2026-06-13T00:00:00Z",
  last_message_time: "2026-06-13T00:00:00Z",
  last_modified: "2026-06-13T00:00:00Z",
  has_tool_use: false,
  has_errors: false,
};

type TestStore = WatcherSlice & {
  selectedSession: ClaudeSession | null;
  selectedProject: { path: string } | null;
  messages: unknown[];
  reloadCurrent: ReturnType<typeof vi.fn>;
  selectProject: ReturnType<typeof vi.fn>;
  setError: ReturnType<typeof vi.fn>;
  invalidateRecentEdits: Mock;
  reloadProjectSessions: Mock;
};

const createTestStore = () =>
  create<TestStore>()((set, get) => ({
    selectedSession,
    selectedProject: null,
    messages: [],
    reloadCurrent: vi.fn().mockResolvedValue(undefined),
    selectProject: vi.fn().mockResolvedValue(undefined),
    invalidateRecentEdits: vi.fn(),
    reloadProjectSessions: vi.fn().mockResolvedValue(undefined),
    setError: vi.fn(),
    ...createWatcherSlice(
      set as Parameters<typeof createWatcherSlice>[0],
      get as unknown as Parameters<typeof createWatcherSlice>[1],
      undefined as never
    ),
  }));

describe("watcherSlice refresh coalescing", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-06-13T00:00:00Z"));
  });

  it("limits a source-only update to the window that still has the session open", async () => {
    const store = createTestStore();
    const sessionPath = "cursor://chat";
    const project = { path: "cursor://project" };
    store.setState({ selectedProject: project });
    await store.getState().triggerSessionRefresh("", sessionPath);
    await vi.advanceTimersByTimeAsync(1800);
    expect(store.getState().lastUpdateTime).toEqual({});
    expect(store.getState().reloadProjectSessions).not.toHaveBeenCalled();

    store.setState({ selectedSession: { ...selectedSession, file_path: sessionPath } });
    await store.getState().triggerSessionRefresh("", sessionPath);
    await vi.advanceTimersByTimeAsync(1800);
    expect(store.getState().reloadProjectSessions).toHaveBeenCalledExactlyOnceWith(project);
    expect(store.getState().reloadCurrent).toHaveBeenCalledExactlyOnceWith("watcher");
  });

  it("refreshes only the open Trae workspace when the shared database changes", async () => {
    const store = createTestStore();
    const project = { path: "trae://abc" };
    store.setState({
      selectedProject: project,
      selectedSession: { ...selectedSession, file_path: "trae://abc#thread" },
    });
    await store.getState().triggerSessionRefresh("trae://ab", "trae://ab");
    await vi.advanceTimersByTimeAsync(1800);
    expect(store.getState().reloadCurrent).not.toHaveBeenCalled();
    await store.getState().triggerSessionRefresh(project.path, project.path);
    await vi.advanceTimersByTimeAsync(1800);
    expect(store.getState().reloadCurrent).toHaveBeenCalledExactlyOnceWith("watcher");
    expect(store.getState().reloadProjectSessions).toHaveBeenCalledExactlyOnceWith(project);
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("refreshes the selected logical project for an exact transcript path", async () => {
    const store = createTestStore();
    const selectedProject = { path: "qwen:///work/bench" };
    store.setState({ selectedProject });
    const physical = "/home/user/.qwen/projects/encoded";
    const { triggerSessionRefresh, reloadProjectSessions } = store.getState();
    await triggerSessionRefresh(physical, "/another/session.jsonl");
    await vi.advanceTimersByTimeAsync(300);
    expect(reloadProjectSessions).not.toHaveBeenCalled();
    await triggerSessionRefresh(physical, selectedSession.file_path);
    await vi.advanceTimersByTimeAsync(300);
    expect(reloadProjectSessions).toHaveBeenCalledExactlyOnceWith(selectedProject);
  });

  it("stops pending work and rejects stale events when watching is disabled", async () => {
    const store = createTestStore();
    const { triggerSessionRefresh, setWatcherEnabled } = store.getState();
    await triggerSessionRefresh("/project", selectedSession.file_path);
    setWatcherEnabled(false);
    await triggerSessionRefresh("/project", selectedSession.file_path);
    await vi.advanceTimersByTimeAsync(5000);
    expect(store.getState().invalidateRecentEdits).not.toHaveBeenCalled();
    expect(store.getState().reloadCurrent).not.toHaveBeenCalled();
    setWatcherEnabled(true);
    await triggerSessionRefresh("/project", selectedSession.file_path);
    await vi.advanceTimersByTimeAsync(1500);
    expect(store.getState().reloadCurrent).toHaveBeenCalledExactlyOnceWith("watcher");
  });

  it("does not renew a past subscription's throttle when an old read finishes", async () => {
    const store = createTestStore();
    let finish!: () => void;
    const pending = new Promise<void>((resolve) => { finish = resolve; });
    const { reloadCurrent, triggerSessionRefresh, setWatcherEnabled } = store.getState();
    reloadCurrent.mockReturnValueOnce(pending);
    await triggerSessionRefresh("/project", selectedSession.file_path);
    await vi.advanceTimersByTimeAsync(1500);
    expect(reloadCurrent).toHaveBeenCalledTimes(1);
    setWatcherEnabled(false);
    setWatcherEnabled(true);
    await triggerSessionRefresh("/project", selectedSession.file_path);
    finish();
    await vi.advanceTimersByTimeAsync(1499);
    expect(reloadCurrent).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(1);
    expect(reloadCurrent).toHaveBeenCalledTimes(2);
  });

  it("retries a queued message read without listing a third time", async () => {
    const store = createTestStore();
    store.setState({ selectedProject: { path: "/project" } });
    const { triggerSessionRefresh, reloadProjectSessions, reloadCurrent } = store.getState();
    let finish!: () => void;
    reloadCurrent.mockReturnValueOnce(new Promise<void>((done) => { finish = done; }));
    await triggerSessionRefresh("/project", selectedSession.file_path);
    await vi.advanceTimersByTimeAsync(1600);
    expect(reloadCurrent).toHaveBeenCalledTimes(1);
    await triggerSessionRefresh("/project", selectedSession.file_path);
    await vi.advanceTimersByTimeAsync(300);
    expect(reloadProjectSessions).toHaveBeenCalledTimes(2);
    finish();
    await vi.advanceTimersByTimeAsync(5100);
    expect(reloadCurrent).toHaveBeenCalledTimes(2);
    expect(reloadProjectSessions).toHaveBeenCalledTimes(2);
  });

  it("waits for a quiet period before refreshing the selected session", async () => {
    const store = createTestStore();

    void store
      .getState()
      .triggerSessionRefresh("/project", selectedSession.file_path);

    await vi.advanceTimersByTimeAsync(1499);
    await flushMicrotasks();
    expect(store.getState().reloadCurrent).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(1);
    await flushMicrotasks();

    expect(store.getState().reloadCurrent).toHaveBeenCalledTimes(1);
  });

  it("keeps deferring selected-session refresh until events go quiet", async () => {
    const store = createTestStore();

    void store
      .getState()
      .triggerSessionRefresh("/project", selectedSession.file_path);

    for (let i = 0; i < 15; i += 1) {
      await vi.advanceTimersByTimeAsync(1000);
      void store
        .getState()
        .triggerSessionRefresh("/project", selectedSession.file_path);
    }

    await vi.advanceTimersByTimeAsync(1499);
    await flushMicrotasks();

    expect(store.getState().reloadCurrent).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(1);
    await flushMicrotasks();

    expect(store.getState().reloadCurrent).toHaveBeenCalledTimes(1);
  });

  it("throttles project update markers for unrelated session events", async () => {
    const store = createTestStore();

    for (let i = 0; i < 50; i += 1) {
      void store.getState().triggerSessionRefresh("/project", `/tmp/${i}.jsonl`);
    }

    expect(store.getState().lastUpdateTime).toEqual({});

    await vi.advanceTimersByTimeAsync(249);
    expect(store.getState().lastUpdateTime).toEqual({});

    await vi.advanceTimersByTimeAsync(1);
    expect(Object.keys(store.getState().lastUpdateTime)).toEqual(["/project"]);
    expect(store.getState().reloadCurrent).not.toHaveBeenCalled();
  });

  it("defers active-session refresh while the user is reading away from the bottom", async () => {
    const store = createTestStore();
    store.setState({ messages: [{}] });
    store.getState().setActiveSessionNearBottom(false);

    void store
      .getState()
      .triggerSessionRefresh("/project", selectedSession.file_path);

    await vi.advanceTimersByTimeAsync(10_000);
    await flushMicrotasks();

    expect(store.getState().reloadCurrent).not.toHaveBeenCalled();
    expect(Object.keys(store.getState().lastUpdateTime)).toEqual(["/project"]);

    store.getState().setActiveSessionNearBottom(true);

    await vi.advanceTimersByTimeAsync(1499);
    await flushMicrotasks();
    expect(store.getState().reloadCurrent).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(1);
    await flushMicrotasks();

    expect(store.getState().reloadCurrent).toHaveBeenCalledTimes(1);
    // Returning to a live tail without another write needs only the body.
    expect(store.getState().invalidateRecentEdits).toHaveBeenCalledTimes(1);
  });

  it("cancels an already scheduled refresh when the user scrolls away from the bottom", async () => {
    const store = createTestStore();
    store.setState({ messages: [{}] });

    void store
      .getState()
      .triggerSessionRefresh("/project", selectedSession.file_path);

    await vi.advanceTimersByTimeAsync(500);
    store.getState().setActiveSessionNearBottom(false);

    await vi.advanceTimersByTimeAsync(10_000);
    await flushMicrotasks();

    expect(store.getState().reloadCurrent).not.toHaveBeenCalled();

    store.getState().setActiveSessionNearBottom(true);

    await vi.advanceTimersByTimeAsync(1499);
    await flushMicrotasks();
    expect(store.getState().reloadCurrent).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(1);
    await flushMicrotasks();

    expect(store.getState().reloadCurrent).toHaveBeenCalledTimes(1);
  });

  it("surfaces selected-session refresh failures from the timer callback, never as the app error", async () => {
    toastMock.error.mockClear();
    const store = createTestStore();
    store
      .getState()
      .reloadCurrent.mockRejectedValueOnce(new Error("load failed"));

    void store
      .getState()
      .triggerSessionRefresh("/project", selectedSession.file_path);

    await vi.advanceTimersByTimeAsync(1500);
    await flushMicrotasks();

    // The open session is one tab's: a notification, and the tabs stay.
    expect(toastMock.error).toHaveBeenCalledWith(expect.stringContaining("load failed"));
    expect(store.getState().setError).not.toHaveBeenCalled();
  });
});

describe("watcherSlice recent-edits invalidation", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-06-13T00:00:00Z"));
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("invalidates the Recent Edits cache for the project that changed", async () => {
    // `selectProject` reloads the session list and never touches analytics, so
    // this is the only place a file write can reach the cache. Without it the
    // panel serves pre-edit rows for as long as the project stays selected.
    const store = createTestStore();
    store.setState({ selectedProject: { path: "/project" } });

    await store.getState().triggerProjectRefresh("/project");

    expect(store.getState().invalidateRecentEdits).toHaveBeenCalledWith(
      "/project"
    );
  });

  it("invalidates even when the changed project is not the selected one", async () => {
    // The cache is keyed by the path it was fetched for, not by the current
    // selection, so an entry can outlive its project being deselected and be
    // served again on the way back.
    const store = createTestStore();
    store.setState({ selectedProject: { path: "/other" } });

    await store.getState().triggerProjectRefresh("/project");

    expect(store.getState().invalidateRecentEdits).toHaveBeenCalledWith(
      "/project"
    );
    expect(store.getState().selectProject).not.toHaveBeenCalled();
  });
});

describe("watcherSlice wildcard events", () => {
  // OpenCode stores sessions in SQLite, so the backend watcher cannot attribute
  // a write to one project/session and emits `opencode://*` instead. Strict
  // equality against the selection dropped every such event, leaving the WebUI
  // frozen until a manual refresh (#566).
  const opencodeSession: ClaudeSession = {
    ...selectedSession,
    file_path: "opencode://hash/session-id",
  };

  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-06-13T00:00:00Z"));
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it.each([
    [undefined, 250],
    [0, 1250],
    [250, 1000],
    [700, 550],
    [1000, 250],
    [1950, 250],
  ] as const)("uses time already elapsed since the last journal write (%s ms)", async (age, wait) => {
    const store = createTestStore();
    store.setState({
      selectedSession: opencodeSession,
      selectedProject: { path: "opencode://hash" },
    });
    const { triggerSessionRefresh, reloadProjectSessions, reloadCurrent } = store.getState();
    await triggerSessionRefresh("opencode://*", "opencode://*", age);
    await vi.advanceTimersByTimeAsync(wait - 1);
    expect(reloadProjectSessions).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(reloadProjectSessions).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(1500 - wait);
    expect(reloadCurrent).toHaveBeenCalledExactlyOnceWith("watcher");
  });

  it.each([
    ["kilo://*", "kilo://hash", "kilo://hash/id"],
    ["opencode://*", "opencode://hash", "opencode://hash/id"],
    ["trae://abc", "trae://abc", "trae://abc#thread"],
  ])("batches the partial WAL and commit notifications for %s", async (event, path, session) => {
    const store = createTestStore();
    store.setState({
      selectedProject: { path },
      selectedSession: { ...selectedSession, file_path: session },
    });
    const { triggerSessionRefresh, reloadProjectSessions, reloadCurrent } = store.getState();
    await triggerSessionRefresh(event, event, 0);
    await vi.advanceTimersByTimeAsync(1100);
    await triggerSessionRefresh(event, event, 50);
    await vi.advanceTimersByTimeAsync(150);
    expect(reloadProjectSessions).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(1349);
    expect(reloadCurrent).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(reloadCurrent).toHaveBeenCalledExactlyOnceWith("watcher");
    expect(reloadProjectSessions).toHaveBeenCalledTimes(1);

    // The next transaction after the batch is independently visible.
    await triggerSessionRefresh(event, event);
    await vi.advanceTimersByTimeAsync(1000);
    expect(reloadProjectSessions).toHaveBeenCalledTimes(2);
  });

  it("keeps listing new sessions promptly when no conversation is open", async () => {
    const store = createTestStore();
    store.setState({ selectedProject: { path: "kilo://hash" }, selectedSession: null });
    await store.getState().triggerSessionRefresh("kilo://*", "kilo://*", 0);
    await vi.advanceTimersByTimeAsync(250);
    expect(store.getState().reloadProjectSessions).toHaveBeenCalledTimes(1);
    expect(store.getState().reloadCurrent).not.toHaveBeenCalled();
  });

  it("bounds list latency during a sustained stream and cancels trailing work", async () => {
    const store = createTestStore();
    store.setState({
      selectedProject: { path: "opencode://hash" },
      selectedSession: opencodeSession,
    });
    const { triggerSessionRefresh, reloadProjectSessions, reloadCurrent } = store.getState();
    for (let i = 0; i < 13; i++) {
      await triggerSessionRefresh("opencode://*", "opencode://*", 250);
      await vi.advanceTimersByTimeAsync(200);
    }
    expect(reloadProjectSessions).toHaveBeenCalledTimes(2);
    store.getState().setWatcherEnabled(false);
    await vi.advanceTimersByTimeAsync(5000);
    expect(reloadProjectSessions).toHaveBeenCalledTimes(2);
    expect(reloadCurrent).not.toHaveBeenCalled();
  });

  it("refreshes the selected OpenCode session and its project list", async () => {
    const store = createTestStore();
    store.setState({
      selectedSession: opencodeSession,
      selectedProject: { path: "opencode://hash" },
    });

    void store
      .getState()
      .triggerSessionRefresh("opencode://*", "opencode://*");

    await vi.advanceTimersByTimeAsync(2000);
    await flushMicrotasks();

    expect(store.getState().reloadProjectSessions).toHaveBeenCalledWith({
      path: "opencode://hash",
    });
    // The watcher reloads the open place; the open session is the OpenCode one.
    expect(store.getState().selectedSession).toBe(opencodeSession);
    expect(store.getState().reloadCurrent).toHaveBeenCalledWith("watcher");
    expect(Object.keys(store.getState().lastUpdateTime)).toEqual([
      "opencode://hash",
    ]);
  });

  it("ignores a wildcard from another provider", async () => {
    const store = createTestStore();
    store.setState({
      selectedSession: opencodeSession,
      selectedProject: { path: "opencode://hash" },
    });

    void store.getState().triggerSessionRefresh("codex://*", "codex://*");

    await vi.advanceTimersByTimeAsync(2000);
    await flushMicrotasks();

    expect(store.getState().reloadCurrent).not.toHaveBeenCalled();
    expect(store.getState().reloadProjectSessions).not.toHaveBeenCalled();
  });
});
