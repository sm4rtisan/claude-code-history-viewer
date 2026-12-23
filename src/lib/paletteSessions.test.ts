import { beforeEach, describe, expect, it, vi } from "vitest";
import type { ClaudeMessage, ClaudeProject, ClaudeSession } from "@/types";
import { paletteSessions } from "./paletteSessions";

const { load } = vi.hoisted(() => ({ load: vi.fn() }));
vi.mock("./preloadSession", () => ({ loadSessionsFor: load }));

const project = (): ClaudeProject => ({
  name: "app", path: "codex:///app", provider: "codex", actual_path: "/app",
  session_count: 3, message_count: 10, last_modified: "",
});
const hit = (sessionId: string, uuid = "m"): ClaudeMessage => ({
  uuid, sessionId, type: "user", role: "user", timestamp: "", content: "query", provider: "codex",
});
const session = (id: string, raw = id): ClaudeSession => ({
  session_id: id, actual_session_id: raw, file_path: `/app/${id}`, project_name: "app",
  message_count: 1, first_message_time: "", last_message_time: "",
  last_modified: "", has_tool_use: false, has_errors: false, provider: "codex",
});

beforeEach(() => { load.mockReset(); });

describe("palette session lookup", () => {
  it("shares a pending preview with a click and keeps provider order for ambiguous IDs", async () => {
    const owner = project();
    const target = hit("raw");
    const first = session("listed", "raw");
    let resolve!: (rows: ClaudeSession[]) => void;
    load.mockReturnValueOnce(new Promise<ClaudeSession[]>((done) => { resolve = done; }));
    const preview = paletteSessions(owner, false, [hit("raw", "other"), target, hit("listed")]);
    const click = paletteSessions(owner, false, [target]);
    expect(load).toHaveBeenCalledExactlyOnceWith(owner, false, ["raw", "listed"]);
    resolve([first, session("raw")]);
    expect((await click).get("raw")).toBe(first);
    expect((await preview).get("listed")).toBe(first);
    expect((await paletteSessions(owner, false, [target])).get("raw")).toBe(first);
    expect(load).toHaveBeenCalledTimes(1);
  });

  it("retries both failures and misses on a later click", async () => {
    const owner = project();
    const result = [hit("a")];
    load.mockRejectedValueOnce(new Error("busy")).mockResolvedValueOnce([]).mockResolvedValueOnce([session("a")]);
    await expect(paletteSessions(owner, false, result)).rejects.toThrow("busy");
    expect((await paletteSessions(owner, false, result)).size).toBe(0);
    expect((await paletteSessions(owner, false, result)).get("a")).toEqual(session("a"));
    expect(load).toHaveBeenCalledTimes(3);
  });

  it("never reuses an old file path across answers, sidechain filters, or rescans", async () => {
    const owner = project();
    load.mockResolvedValueOnce([session("old", "a")]).mockResolvedValueOnce([session("moved", "a")])
      .mockResolvedValueOnce([session("filtered", "a")]).mockResolvedValueOnce([session("rescanned", "a")]);
    const result = hit("a");
    await paletteSessions(owner, false, [hit("a")]);
    expect((await paletteSessions(owner, false, [result])).get("a")?.session_id).toBe("moved");
    expect((await paletteSessions(owner, true, [result])).get("a")?.session_id).toBe("filtered");
    expect((await paletteSessions({ ...owner }, true, [result])).get("a")?.session_id).toBe("rescanned");
  });
});
