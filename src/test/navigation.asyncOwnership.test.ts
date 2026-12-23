/**
 * One ownership rule for every async write (plan §4.2, `src/navigation/ownership.ts`):
 *
 * - feedback (global error, toast, warning) and URL / target writes: only
 *   while no navigation has begun since the work started AND the project /
 *   session it was asked for is still the open one;
 * - data: only the latest request of its kind, for the context it was asked
 *   for;
 * - spinners: cleared by the request that raised them, unless a newer request
 *   of the same kind has taken the spinner over.
 *
 * Ported from the second independent T2 review's supplemental probes
 * (scratch/t2-review/review-2.md R1-R4, R6); each failed at e7646271.
 * The subagent request-identity, search-clear and single-report cases come
 * from the third review (scratch/t2-review/review-3.md R1, R3, R4); each
 * failed at 08a2a4e3.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";
import type { ClaudeMessage, ClaudeProject, ClaudeSession, MessagePage } from "@/types";

const apiMock = vi.hoisted(() => vi.fn());
vi.mock("@/services/api", () => ({ api: apiMock }));
vi.mock("sonner", () => ({
  toast: { error: vi.fn(), success: vi.fn(), warning: vi.fn(), info: vi.fn() },
}));

vi.mock("react-i18next", async (importOriginal) => {
  const actual = await importOriginal<typeof import("react-i18next")>();
  return { ...actual, useTranslation: () => ({ t: (key: string) => key }) };
});

import { toast } from "sonner";
import { clearSearchIndex } from "@/utils/searchIndex";
import { occurrenceAt, occurrenceCount, type SessionSearchHit } from "@/utils/sessionMatches";
import { PROVIDER_IDS } from "@/utils/providers";
import { useAppStore } from "@/store/useAppStore";
import { useAnalyticsNavigation } from "@/hooks/analytics/useAnalyticsNavigation";

const project = (name: string): ClaudeProject => ({
  name,
  path: `/p/${name}`,
  actual_path: `/home/${name}`,
  session_count: 1,
  message_count: 1,
  last_modified: "",
  provider: "claude",
});
const sessionOf = (p: ClaudeProject, id: string): ClaudeSession => ({
  session_id: id,
  actual_session_id: id,
  file_path: `${p.path}/${id}.jsonl`,
  project_name: p.name,
  message_count: 1,
  first_message_time: "",
  last_message_time: "",
  last_modified: "",
  has_tool_use: false,
  has_errors: false,
  provider: "claude",
});

const A = project("a");
const B = project("b");
const A1 = sessionOf(A, "a1");
const A2 = sessionOf(A, "a2");
const B1 = sessionOf(B, "b1");
const LISTS: Record<string, ClaudeSession[]> = { [A.path]: [A1, A2], [B.path]: [B1] };

const message = (uuid: string) => ({ uuid, type: "user", content: uuid }) as ClaudeMessage;
const page = (): MessagePage => ({
  messages: [message("loaded")],
  total_count: 2,
  has_more: true,
  next_offset: 1,
});

function gate<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const pristine = useAppStore.getState();
const state = () => useAppStore.getState();
let overrides: Record<string, (args: Record<string, unknown>) => unknown>;

beforeEach(() => {
  overrides = {};
  vi.mocked(toast.error).mockClear();
  vi.mocked(toast.warning).mockClear();
  vi.mocked(toast.info).mockClear();
  apiMock.mockReset();
  apiMock.mockImplementation(async (cmd: string, args: Record<string, unknown> = {}) => {
    if (overrides[cmd]) return overrides[cmd](args);
    if (cmd === "scan_projects" || cmd === "scan_all_projects") return [A, B];
    if (cmd === "load_provider_sessions_page") {
      const sessions = LISTS[String(args.projectPath)] ?? [];
      return { sessions, total: sessions.length, nextOffset: sessions.length, hasMore: false };
    }
    if (cmd === "load_provider_session_by_path") return null;
    if (cmd === "load_provider_messages_paginated") return page();
    if (cmd === "get_session_subagents" || cmd === "get_git_log") return [];
    if (cmd === "get_session_token_stats") {
      return { session_id: String(args.sessionPath).includes("b1") ? "b1" : "a1" };
    }
    if (cmd === "get_project_token_stats") {
      return { items: [], total_count: 0, offset: 0, limit: 20, has_more: false };
    }
    return null;
  });
  vi.spyOn(console, "error").mockImplementation(() => {});
  vi.spyOn(console, "warn").mockImplementation(() => {});
  vi.spyOn(console, "log").mockImplementation(() => {});
  useAppStore.setState(pristine, true);
  useAppStore.setState({ claudePath: "/home/.claude", projects: [A, B] });
  window.history.replaceState({}, "", "/");
});
afterEach(() => vi.restoreAllMocks());

describe("feedback is owned by place and context (R1, R6)", () => {
  it("a refresh scan failing after the user moved to Settings raises no global error", async () => {
    await state().navigate({ project: A, session: A1 });
    const scan = gate<ClaudeProject[]>();
    overrides.scan_projects = () => scan.promise;
    const refresh = state().refreshAllConversations();
    await state().navigate({ view: "settingsManager" });
    scan.reject(new Error("obsolete refresh scan failure"));
    await refresh;
    expect(state().view).toBe("settingsManager");
    expect(state().isRefreshingAllConversations).toBe(false);
    expect(state().isLoadingProjects).toBe(false);
    expect(state().error).toBeNull();
  });

  it("a scan failure with no navigation since still reports its error", async () => {
    overrides.scan_projects = () => Promise.reject(new Error("scan failed"));
    await state().scanProjects();
    expect(state().error?.message).toContain("scan failed");
  });

  it("a same-session offset failure after a screen switch does not toast", async () => {
    await state().navigate({ project: A, session: A1 });
    const locate = gate<number>();
    overrides.get_provider_message_offset = () => locate.promise;
    const locating = state().ensureMessageLoaded("old-target");
    await state().navigate({ view: "settingsManager" });
    locate.reject(new Error("obsolete same-session offset failure"));
    expect(await locating).toBe(false);
    expect(toast.error).not.toHaveBeenCalled();
  });

  it("a conversation-only token fallback after a screen switch does not warn", async () => {
    await state().navigate({ project: A, session: A1 });
    const token = gate<unknown>();
    overrides.get_session_token_stats = (args) =>
      args.statsMode === "conversation_only" ? token.promise : { session_id: "a1" };
    const loading = state().loadSessionTokenStats(A1.file_path);
    await state().navigate({ view: "settingsManager" });
    token.reject(new Error("obsolete conversation stats failure"));
    await loading;
    expect(state().isLoadingTokenStats).toBe(false);
    expect(toast.warning).not.toHaveBeenCalled();
  });

  it("a subagent failure after a screen switch does not warn", async () => {
    await state().navigate({ project: A, session: A1 });
    const agents = gate<never>();
    overrides.get_session_subagents = () => agents.promise;
    const loading = state().loadSubagents(A1.file_path, []);
    await state().navigate({ view: "settingsManager" });
    agents.reject(new Error("obsolete subagent failure"));
    await loading;
    expect(toast.warning).not.toHaveBeenCalled();
  });

  it("a subagent failure with no navigation since still warns", async () => {
    await state().navigate({ project: A, session: A1 });
    overrides.get_session_subagents = () => Promise.reject(new Error("subagents failed"));
    await state().loadSubagents(A1.file_path, []);
    expect(toast.warning).toHaveBeenCalledTimes(1);
  });
});

describe("spinners are cleared by the request that raised them (R2)", () => {
  it("a message load abandoned for a project-only move does not strand the spinner", async () => {
    await state().navigate({ project: A, session: A1 });
    const load = gate<MessagePage>();
    overrides.load_provider_messages_paginated = () => load.promise;
    const opening = state().navigate({ session: A2 });
    await state().navigate({ project: B });
    load.resolve(page());
    expect(await opening).toBe(false);
    expect(state().selectedSession).toBeNull();
    expect(state().isLoadingMessages).toBe(false);
  });

  it("an older message load never clears a newer load's spinner", async () => {
    await state().navigate({ project: A, session: A1 });
    const first = gate<MessagePage>();
    const second = gate<MessagePage>();
    const loads = [first, second];
    overrides.load_provider_messages_paginated = () => loads.shift()!.promise;
    const openingA2 = state().navigate({ session: A2 });
    const openingA1 = state().navigate({ session: A1 });
    first.resolve(page());
    await openingA2;
    expect(state().isLoadingMessages).toBe(true);
    second.resolve(page());
    await openingA1;
    expect(state().isLoadingMessages).toBe(false);
  });

  it("an older-page load abandoned for a project-only move does not strand its flag", async () => {
    await state().navigate({ project: A, session: A1 });
    const older = gate<MessagePage>();
    overrides.load_provider_messages_paginated = () => older.promise;
    const loading = state().loadMoreMessages();
    await vi.waitFor(() => expect(state().pagination.isLoadingMore).toBe(true));
    await state().navigate({ project: B });
    older.resolve(page());
    await loading;
    expect(state().pagination.isLoadingMore).toBe(false);
  });

  it("an in-session search abandoned by a session switch does not strand its spinner", async () => {
    await state().navigate({ project: A, session: A1 });
    const hits = gate<SessionSearchHit[]>();
    overrides.search_session_messages = () => hits.promise;
    const searching = state().setSessionSearchQuery("loaded");
    expect(state().sessionSearch.isSearching).toBe(true);
    await state().navigate({ session: A2 });
    hits.resolve([{ messageUuid: "loaded", messageIndex: 1, matchCount: 1 }]);
    await searching;
    expect(state().sessionSearch.isSearching).toBe(false);
    expect(state().sessionSearch.matches).toEqual([]);
  });
});

describe("in-session search over paged transcripts", () => {
  // Model a complete 200-row window with two records outside the page.
  const tail = (): MessagePage => ({
    messages: Array.from({ length: 200 }, (_, i) => message(`entry-${i + 2}`)),
    total_count: 202,
    has_more: true,
    next_offset: 200,
  });

  it("updates a live find without navigating away from the new tail, even when the old search missed", async () => {
    overrides.load_provider_messages_paginated = tail;
    await state().navigate({ project: A, session: A1 });
    overrides.search_session_messages = () => [];
    await state().setSessionSearchQuery("arrived");
    expect(state().sessionSearch.matches).toHaveLength(0);

    overrides.load_provider_messages_paginated = () => ({
      ...tail(), messages: [...tail().messages.slice(1), message("arrived")], total_count: 203,
    });
    overrides.search_session_messages = () => [
      { messageUuid: "arrived", messageIndex: 202, matchCount: 1 },
    ];
    await state().reloadCurrent("watcher");
    await vi.waitFor(() => expect(state().sessionSearch.matches).toHaveLength(1));
    expect(state().sessionSearch).toMatchObject({
      currentMatchIndex: 0, preserveScroll: true, isSearching: false,
    });
    expect(state().messages).toHaveLength(200);
    expect(state().messages.at(-1)?.uuid).toBe("arrived");
    state().goToNextMatch();
    expect(state().sessionSearch.preserveScroll).toBeFalsy();
    expect(apiMock.mock.calls.some(([cmd]) => cmd === "load_provider_messages")).toBe(false);
  });

  it("keeps the selected occurrence across new hits and edits outside the visible page", async () => {
    overrides.load_provider_messages_paginated = tail;
    await state().navigate({ project: A, session: A1 });
    const hits = [{ messageUuid: "old", messageIndex: 0, matchCount: 3 }];
    overrides.search_session_messages = () => hits;
    await state().setSessionSearchQuery("a");
    state().goToNextMatch();
    hits.unshift({ messageUuid: "middle", messageIndex: 1, matchCount: 12 });
    await state().reloadCurrent("watcher");
    await vi.waitFor(() => expect(state().sessionSearch.currentMatchIndex).toBe(13));
    const updated = state().sessionSearch;
    expect(occurrenceAt(updated.matches, updated.currentMatchIndex))
      .toMatchObject({ messageUuid: "old", matchIndex: 1 });
    expect(updated.preserveScroll).toBe(true);
    state().goToPrevMatch();
    expect(state().sessionSearch.preserveScroll).toBeFalsy();

    hits.splice(1);
    await state().reloadCurrent("watcher");
    await vi.waitFor(() => expect(state().sessionSearch.currentMatchIndex).toBe(0));
    expect(state().sessionSearch.preserveScroll).toBe(true);
    state().goToMatchIndex(2);
    expect(state().sessionSearch.preserveScroll).toBeFalsy();
    hits.length = 0;
    await state().reloadCurrent("watcher");
    await vi.waitFor(() => expect(state().sessionSearch.matches).toHaveLength(0));
    expect(state().sessionSearch.currentMatchIndex).toBe(-1);
  });

  it("updates a fully loaded session locally when watching and ignores an unchanged idle page", async () => {
    const rows = [message("loaded")];
    overrides.load_provider_messages_paginated = () => ({
      messages: [...rows], total_count: rows.length, has_more: false, next_offset: rows.length,
    });
    await state().navigate({ project: A, session: A1 });
    await state().setSessionSearchQuery("added");
    const previous = state().sessionSearch;
    await state().reloadCurrent("watcher");
    expect(state().sessionSearch).toBe(previous);
    rows.push(message("added"));
    await state().reloadCurrent("watcher");
    await vi.waitFor(() => expect(state().sessionSearch.matches).toHaveLength(1));
    expect(state().sessionSearch).toMatchObject({ preserveScroll: true, isSearching: false });
    expect(apiMock.mock.calls.some(([cmd]) => cmd === "search_session_messages" || cmd === "load_provider_messages")).toBe(false);
  });

  it("retains an in-flight worker and its index when a full transcript is unchanged", async () => {
    const rows = Array.from({ length: 201 }, (_, index) => message("row-" + index));
    overrides.load_provider_messages_paginated = () => ({
      messages: [...rows], total_count: rows.length, has_more: false, next_offset: rows.length,
    });
    const worker = {
      postMessage: vi.fn(),
      terminate: vi.fn(),
      onmessage: null as null | ((event: { data: unknown }) => void),
    };
    vi.stubGlobal("Worker", class {
      constructor() { return worker; }
    });
    try {
      await state().navigate({ project: A, session: A1 });
      const searching = state().setSessionSearchQuery("row-200");
      await vi.waitFor(() => expect(worker.postMessage).toHaveBeenCalledOnce());
      expect(worker.postMessage.mock.calls[0]?.[0]?.type).toBe("build");
      await state().reloadCurrent("watcher");
      expect(worker.terminate).not.toHaveBeenCalled();
      worker.onmessage!({ data: { type: "build-complete", count: rows.length } });
      const request = worker.postMessage.mock.calls.at(-1)![0];
      expect(request.query).toBe("row-200");
      const results = [{ messageUuid: "row-200", messageIndex: 200, matchCount: 1 }];
      worker.onmessage!({ data: { type: "search-result", id: request.id, results } });
      await searching;
      expect(state().sessionSearch.matches[0]?.messageUuid).toBe("row-200");
      await state().reloadCurrent("watcher");
      expect(worker.terminate).not.toHaveBeenCalled();
      expect(worker.postMessage).toHaveBeenCalledTimes(2);
    } finally {
      clearSearchIndex();
      vi.unstubAllGlobals();
    }
  });

  it("a live update cannot replace a newer query or restore a cleared search", async () => {
    overrides.load_provider_messages_paginated = tail;
    await state().navigate({ project: A, session: A1 });
    overrides.search_session_messages = () => [];
    await state().setSessionSearchQuery("first");
    const late = gate<SessionSearchHit[]>();
    const queued = vi.fn(() => late.promise);
    overrides.search_session_messages = queued;
    await state().reloadCurrent("watcher");
    expect(queued).toHaveBeenCalledOnce();
    expect(state().sessionSearch.isSearching).toBe(false);
    overrides.search_session_messages = () => [];
    const replacing = state().setSessionSearchQuery("replacement");
    late.resolve([{ messageUuid: "old", messageIndex: 0, matchCount: 1 }]);
    await replacing;
    expect(state().sessionSearch).toMatchObject({
      query: "replacement", isSearching: false, matches: [],
    });
    const dropped = gate<SessionSearchHit[]>();
    overrides.search_session_messages = () => dropped.promise;
    await state().reloadCurrent("watcher");
    state().clearSessionSearch();
    dropped.resolve([{ messageUuid: "old", messageIndex: 0, matchCount: 1 }]);
    await dropped.promise;
    await Promise.resolve();
    expect(state().sessionSearch).toMatchObject({ query: "", matches: [], isSearching: false });
  });

  it("finishes an explicit search with the newer page if the watcher wins the race", async () => {
    overrides.load_provider_messages_paginated = tail;
    await state().navigate({ project: A, session: A1 });
    const old = gate<SessionSearchHit[]>();
    overrides.search_session_messages = () => old.promise;
    const searching = state().setSessionSearchQuery("new");
    overrides.search_session_messages = () => [
      { messageUuid: "new", messageIndex: 201, matchCount: 1 },
    ];
    await state().reloadCurrent("watcher");
    expect(state().sessionSearch.isSearching).toBe(true);
    old.resolve([]);
    await searching;
    await vi.waitFor(() => expect(state().sessionSearch.matches[0]?.messageUuid).toBe("new"));
    expect(state().sessionSearch.isSearching).toBe(false);
    expect(state().sessionSearch.preserveScroll).toBeFalsy();
  });

  it("honors an explicit result selection made during a live recount", async () => {
    overrides.load_provider_messages_paginated = tail;
    await state().navigate({ project: A, session: A1 });
    const hits = [{ messageUuid: "old", messageIndex: 0, matchCount: 2 }];
    overrides.search_session_messages = () => hits;
    await state().setSessionSearchQuery("a");
    const late = gate<SessionSearchHit[]>();
    overrides.search_session_messages = () => late.promise;
    await state().reloadCurrent("watcher");
    state().goToNextMatch();
    late.resolve([{ messageUuid: "added", messageIndex: 201, matchCount: 3 }, ...hits]);
    await vi.waitFor(() => expect(state().sessionSearch.currentMatchIndex).toBe(4));
    expect(state().sessionSearch.preserveScroll).toBeFalsy();
  });

  it("keeps one group per message while navigating individual occurrences, including wraparound", async () => {
    await state().navigate({ project: A, session: A1 });
    const window = state().messages;
    const hits: SessionSearchHit[] = [
      { messageUuid: "loaded", messageIndex: 1, matchCount: 1_000_000 },
      { messageUuid: "old", messageIndex: 0, matchCount: 2 },
    ];
    overrides.search_session_messages = () => hits;
    await state().setSessionSearchQuery("a");
    const { matches } = state().sessionSearch;
    expect(matches).toHaveLength(2);
    expect(occurrenceCount(matches)).toBe(1_000_002);
    const current = () => occurrenceAt(matches, state().sessionSearch.currentMatchIndex);
    expect(current()).toMatchObject({ messageUuid: "loaded", matchIndex: 999_999 });
    state().goToNextMatch();
    expect(current()?.matchIndex).toBe(999_998);
    state().goToMatchIndex(1_000_000);
    expect(current()).toMatchObject({ messageUuid: "old", matchIndex: 1 });
    state().goToPrevMatch();
    expect(current()).toMatchObject({ messageUuid: "loaded", matchIndex: 0 });
    state().goToMatchIndex(0);
    state().goToPrevMatch();
    expect(current()).toMatchObject({ messageUuid: "old", matchIndex: 0 });
    state().goToNextMatch();
    expect(state().sessionSearch.currentMatchIndex).toBe(0);
    expect(state().messages).toBe(window);
    expect(state().sessionSearch.results).toEqual([]);
    expect(apiMock.mock.calls.some(([cmd]) => cmd === "load_provider_messages")).toBe(false);
  });

  it("uses the selected path and subagent filters even if only newer pages are missing", async () => {
    await state().navigate({ project: A, session: A1 });
    useAppStore.setState({
      pagination: { ...state().pagination, hasMore: false, newerOffset: 2 },
      excludeSidechain: true,
      showSystemMessages: false,
      parentSessionStack: [A2],
      conversationBranches: {
        points: [{ parentUuid: "fork", optionIds: [0, 1], defaultOption: 1, parentOption: null }],
        options: [
          { point: 0, headUuid: "a", anchorUuid: "a" },
          { point: 0, headUuid: "b", anchorUuid: "b" },
        ],
        membership: { a: 0, b: 1, c: 1 },
      },
      branchSelections: { fork: "a" },
    });
    overrides.search_session_messages = () => [];
    state().setSearchFilterType("toolId");
    await state().setSessionSearchQuery("call");
    expect(apiMock).toHaveBeenCalledWith("search_session_messages", {
      sessionPath: A1.file_path, provider: "claude",
      excludeSidechain: false, showSystemMessages: false, hiddenUuids: ["b", "c"],
      query: "call", filterType: "toolId",
    });
    expect(state().sessionSearch.currentMatchIndex).toBe(-1);
  });

  it.each(PROVIDER_IDS)("searches a partial %s transcript without a full fetch", async (provider) => {
    await state().navigate({ project: A, session: A1 });
    useAppStore.setState({ selectedSession: { ...A1, provider } });
    const visible = state().messages;
    overrides.search_session_messages = () => [
      { messageUuid: "old", messageIndex: 0, matchCount: 2 },
    ];
    await state().setSessionSearchQuery("old");
    expect(apiMock).toHaveBeenCalledWith("search_session_messages", expect.objectContaining({
      provider, sessionPath: A1.file_path, query: "old",
    }));
    expect(apiMock.mock.calls.some(([cmd]) => cmd === "load_provider_messages")).toBe(false);
    expect(state().messages).toBe(visible);
    expect(occurrenceCount(state().sessionSearch.matches)).toBe(2);
  });

  it("ignores stale Codex responses after another query, a filter change, or clearing", async () => {
    await state().navigate({ project: A, session: A1 });
    useAppStore.setState({ selectedSession: { ...A1, provider: "codex" } });
    const previous = gate<SessionSearchHit[]>();
    overrides.search_session_messages = ({ query }) => query === "first"
      ? previous.promise
      : [{ messageUuid: "latest", messageIndex: 1, matchCount: 1 }];
    const a = state().setSessionSearchQuery("first");
    const skipped = state().setSessionSearchQuery("middle");
    const latest = state().setSessionSearchQuery("next");
    previous.resolve([]);
    await Promise.all([a, skipped, latest]);
    expect(apiMock.mock.calls.filter(([cmd]) => cmd === "search_session_messages")
      .map(([, args]) => args.query)).toEqual(["first", "next"]);
    expect(apiMock).toHaveBeenCalledWith("search_session_messages", expect.objectContaining({ provider: "codex" }));
    expect(state().sessionSearch.matches[0]?.messageUuid).toBe("latest");
    for (const reset of [() => state().setSearchFilterType("toolId"), () => state().clearSessionSearch()]) {
      const pending = gate<SessionSearchHit[]>();
      overrides.search_session_messages = () => pending.promise;
      const request = state().setSessionSearchQuery("new");
      reset();
      pending.reject(new Error("late failure"));
      await request;
      expect(state().sessionSearch.matches).toEqual([]);
      expect(state().sessionSearch.isSearching).toBe(false);
      expect(toast.error).not.toHaveBeenCalled();
    }
  });

  it("refreshes hidden matches after a display filter changes an otherwise identical window", async () => {
    await state().navigate({ project: A, session: A1 });
    useAppStore.setState({ showSystemMessages: true });
    overrides.search_session_messages = ({ showSystemMessages }) => showSystemMessages
      ? [{ messageUuid: "old-progress", messageIndex: 0, matchCount: 1 }] : [];
    await state().setSessionSearchQuery("progress");
    expect(state().sessionSearch.matches[0]?.messageUuid).toBe("old-progress");
    useAppStore.setState({ showSystemMessages: false });
    await state().reloadCurrent("filter");
    await vi.waitFor(() => expect(state().sessionSearch.matches).toEqual([]));
    expect(state().sessionSearch.query).toBe("progress");
    expect(apiMock.mock.calls.filter(([cmd]) => cmd === "search_session_messages")
      .map(([, args]) => args.showSystemMessages)).toEqual([true, false]);
  });

  it("groups dense matches in fully loaded sessions and never reuses a stale window", async () => {
    await state().navigate({ project: A, session: A1 });
    const messages = [
      { ...message("old"), content: "aa" },
      { ...message("new"), content: "a".repeat(10_000) },
    ];
    useAppStore.setState({
      messages,
      pagination: { ...state().pagination, hasMore: false, totalCount: 2, currentOffset: 2 },
    });
    await state().setSessionSearchQuery("a");
    const { matches } = state().sessionSearch;
    expect(matches).toHaveLength(2);
    expect(occurrenceCount(matches)).toBe(10_002);
    expect(occurrenceAt(matches, 9_999)).toMatchObject({ messageUuid: "new", matchIndex: 0 });
    expect(occurrenceAt(matches, 10_000)).toMatchObject({ messageUuid: "old", matchIndex: 1 });
    useAppStore.setState({ messages: [message("other"), message("row")] });
    await state().setSessionSearchQuery("a");
    expect(state().sessionSearch.matches).toEqual([]);
    expect(apiMock.mock.calls.some(([cmd]) => cmd === "search_session_messages")).toBe(false);
  });

  it("reuses complete windows locally without changing the existing occurrence order", async () => {
    await state().navigate({ project: A, session: A1 });
    useAppStore.setState({
      messages: [message("loaded")],
      pagination: { ...state().pagination, hasMore: false, totalCount: 1, currentOffset: 1 },
    });
    await state().setSessionSearchQuery("d");
    const { matches } = state().sessionSearch;
    expect(occurrenceCount(matches)).toBe(2);
    expect(occurrenceAt(matches, 0)?.matchIndex).toBe(1);
    expect(occurrenceAt(matches, 1)?.matchIndex).toBe(0);
    expect(apiMock.mock.calls.some(([cmd]) => cmd === "search_session_messages")).toBe(false);
    expect(apiMock.mock.calls.some(([cmd]) => cmd === "load_provider_messages")).toBe(false);
  });
});

describe("message target follows the selection atomically (R4)", () => {
  it("a cancelled session navigation drops the outgoing session's target", async () => {
    await state().navigate({ project: A, session: A1, messageId: "only-in-A1" });
    const load = gate<MessagePage>();
    overrides.load_provider_messages_paginated = () => load.promise;
    const opening = state().navigate({ session: A2 });
    await state().navigate({ view: "settingsManager" });
    load.resolve(page());
    expect(await opening).toBe(false);
    expect(state().selectedSession?.file_path).toBe(A2.file_path);
    expect(state().targetMessageUuid).toBeNull();
  });
});

describe("token data is owned by the context it was asked for (R3)", () => {
  it("A's session token stats do not land after moving to B without another request", async () => {
    await state().navigate({ project: A, session: A1 });
    const token = gate<unknown>();
    overrides.get_session_token_stats = () => token.promise;
    const loading = state().loadSessionTokenStats(A1.file_path);
    await state().navigate({ project: B, session: B1 });
    token.resolve({ session_id: "a1" });
    await loading;
    expect(state().sessionTokenStats?.session_id).not.toBe("a1");
    expect(state().isLoadingTokenStats).toBe(false);
  });

  it("A's project token stats do not land after moving to B without another request", async () => {
    await state().navigate({ project: A, session: A1 });
    const token = gate<unknown>();
    overrides.get_project_token_stats = () => token.promise;
    const loading = state().loadProjectTokenStats(A.path);
    await state().navigate({ project: B, session: B1 });
    token.resolve({
      items: [{ session_id: "a1" }],
      total_count: 1,
      offset: 0,
      limit: 20,
      has_more: false,
    });
    await loading;
    expect(state().projectTokenStats.map((row) => row.session_id)).not.toContain("a1");
    expect(state().isLoadingTokenStats).toBe(false);
  });

  it("same-context token stats still land after a screen-only move (cache warming)", async () => {
    await state().navigate({ project: A, session: A1 });
    const token = gate<unknown>();
    overrides.get_session_token_stats = () => token.promise;
    const loading = state().loadSessionTokenStats(A1.file_path);
    await state().navigate({ view: "settingsManager" });
    token.resolve({ session_id: "a1" });
    await loading;
    expect(state().sessionTokenStats?.session_id).toBe("a1");
  });
});

describe("subagent data is owned by the latest request of the session (review-3 R1)", () => {
  const agent = {
    agent_id: "new",
    file_path: "/p/a/subagents/agent-new.jsonl",
    tool_use_id: "new-tool",
    message_count: 1,
  };

  it("an older same-session failure does not erase the newer request's subagents", async () => {
    await state().navigate({ project: A, session: A1 });
    const old = gate<unknown[]>();
    const next = gate<unknown[]>();
    let n = 0;
    overrides.get_session_subagents = () => (++n === 1 ? old.promise : next.promise);
    const first = state().loadSubagents(A1.file_path, []);
    const second = state().loadSubagents(A1.file_path, []);
    next.resolve([agent]);
    await second;
    old.reject(new Error("stale subagent error"));
    await first;
    expect(state().subagentSessions).toEqual([agent]);
    expect(state().toolUseToSubagentMap.get("new-tool")).toBe(agent.file_path);
    expect(toast.warning).not.toHaveBeenCalled();
  });

  it("an older reload's subagent list does not replace the newer reload's", async () => {
    await state().navigate({ project: A, session: A1 });
    let reload = 0;
    overrides.load_provider_messages_paginated = () => ({
      ...page(),
      messages: [message(`reload-${++reload}`)],
    });
    const old = gate<unknown[]>();
    const next = gate<unknown[]>();
    const pending = [old, next];
    overrides.get_session_subagents = () => pending.shift()!.promise;
    await state().reloadCurrent("watcher");
    await state().reloadCurrent("watcher");
    expect(pending).toHaveLength(0);
    next.resolve([agent]);
    await vi.waitFor(() => expect(state().subagentSessions).toEqual([agent]));
    old.resolve([]);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(state().subagentSessions).toEqual([agent]);
    expect(state().toolUseToSubagentMap.get("new-tool")).toBe(agent.file_path);
  });

  it("a new session load supersedes the outstanding subagent request", async () => {
    await state().navigate({ project: A, session: A1 });
    const stale = gate<unknown[]>();
    overrides.get_session_subagents = () => stale.promise;
    const staleLoad = state().loadSubagents(A1.file_path, []);
    const held = gate<MessagePage>();
    overrides.load_provider_messages_paginated = () => held.promise;
    const toA2 = state().navigate({ session: A2 });
    const backToA1 = state().navigate({ session: A1 });
    await vi.waitFor(() => {
      expect(state().selectedSession?.file_path).toBe(A1.file_path);
      expect(state().isLoadingMessages).toBe(true);
    });
    stale.resolve([agent]);
    await staleLoad;
    expect(state().subagentSessions).toEqual([]);
    held.resolve(page());
    await Promise.all([toA2, backToA1]);
  });
});

describe("clearing the global search drops its pending results (review-3 R3)", () => {
  it("an earlier search that succeeds after the clear leaves the results empty", async () => {
    const old = gate<ClaudeMessage[]>();
    overrides.search_messages = () => old.promise;
    const searching = state().searchMessages("old");
    await state().searchMessages("");
    old.resolve([message("old-hit")]);
    await searching;
    expect(state().searchQuery).toBe("");
    expect(state().searchResults).toEqual([]);
  });

  it("an earlier search that fails after the clear raises no error", async () => {
    const old = gate<ClaudeMessage[]>();
    overrides.search_messages = () => old.promise;
    const searching = state().searchMessages("old");
    await state().searchMessages("");
    old.reject(new Error("obsolete search failure"));
    await searching;
    expect(state().error).toBeNull();
  });
});

describe("one failure is reported once (review-3 R4)", () => {
  it("a project summary failure on a stats-mode change raises one error toast", async () => {
    await state().navigate({ project: A, session: A1, view: "analytics" });
    vi.mocked(toast.error).mockClear();
    overrides.get_project_stats_summary = () =>
      Promise.reject(new Error("summary failed"));
    const { result } = renderHook(() => useAnalyticsNavigation());
    await act(() => result.current.setStatsMode("conversation_only"));
    expect(toast.error).toHaveBeenCalledTimes(1);
    // Recorded on the screen that asked, not as the app-wide error screen.
    expect(state().analytics.projectSummaryError).toBeTruthy();
    expect(state().error).toBeNull();
  });
});
