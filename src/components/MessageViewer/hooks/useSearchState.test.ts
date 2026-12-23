/**
 * The transcript's find field starts empty for another transcript: another
 * session, or another tab even on the same session (T8 review #5 - the find
 * is not carried from one tab into the next).
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";
import { useSearchState } from "./useSearchState";

describe("useSearchState", () => {
  it("clears the field when the transcript it searches changes (session or tab)", () => {
    const onSearchChange = vi.fn();
    const { result, rerender } = renderHook(({ resetKey }) => useSearchState({ onSearchChange, resetKey }), {
      initialProps: { resetKey: "tab-1:s1" },
    });
    act(() => result.current.setSearchQuery("needle"));
    expect(result.current.searchQuery).toBe("needle");

    rerender({ resetKey: "tab-2:s1" });
    expect(result.current.searchQuery).toBe("");

    act(() => result.current.setSearchQuery("again"));
    rerender({ resetKey: "tab-2:s2" });
    expect(result.current.searchQuery).toBe("");
    expect(onSearchChange).toHaveBeenLastCalledWith("");
  });
});

describe("useSearchState with a paged transcript", () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  const setup = (paged = true) => {
    const onSearchChange = vi.fn();
    const view = renderHook(({ resetKey }) => useSearchState({ onSearchChange, paged, resetKey }), {
      initialProps: { resetKey: "tab-1:s1" },
    });
    onSearchChange.mockClear();
    const type = (value: string) => act(() => {
      view.result.current.handleSearchInput({ target: { value } } as React.ChangeEvent<HTMLInputElement>);
    });
    const tick = (ms: number) => act(() => { vi.advanceTimersByTime(ms); });
    return { ...view, onSearchChange, type, tick };
  };

  it.each([120, 240])("updates the field at %i ms intervals but searches only the completed phrase", (interval) => {
    const { result, onSearchChange, type, tick } = setup();
    const query = "case-009888";
    for (let i = 1; i <= query.length; i++) {
      type(query.slice(0, i));
      tick(interval);
      expect(result.current.searchQuery).toBe(query.slice(0, i));
    }
    expect(result.current.isSearchPending).toBe(true);
    expect(onSearchChange).not.toHaveBeenCalled();
    tick(100);
    expect(onSearchChange.mock.calls).toEqual([[query]]);
    expect(result.current.isSearchPending).toBe(false);
  });

  it("shows the partial matches when the reader pauses, even on a large session", () => {
    const { result, type, tick, onSearchChange } = setup();
    type("a");
    tick(240);
    type("ab");
    tick(320);
    expect(onSearchChange.mock.calls).toEqual([["ab"]]);
    expect(result.current.isSearchPending).toBe(false);
    type("abc");
    tick(320);
    expect(onSearchChange.mock.calls).toEqual([["ab"], ["abc"]]);
  });

  it("can submit the current edit immediately without a second delayed search", () => {
    const { result, onSearchChange, type, tick } = setup();
    type("한");
    type("한글");
    expect(onSearchChange).not.toHaveBeenCalled();
    act(() => result.current.setSearchQuery(result.current.searchQuery));
    expect(onSearchChange.mock.calls).toEqual([["한글"]]);
    tick(500);
    expect(onSearchChange).toHaveBeenCalledOnce();
  });

  it("keeps whole phrases immediate and drops obsolete hits below the minimum", () => {
    const { onSearchChange, type, tick } = setup();
    type("needle");
    expect(onSearchChange.mock.calls).toEqual([["needle"]]);
    type("needl");
    type("n");
    tick(500);
    expect(onSearchChange.mock.calls).toEqual([["needle"], [""]]);
  });

  it("leaves incremental typing immediate for a fully loaded conversation", () => {
    const { onSearchChange, type } = setup(false);
    type("a");
    type("ab");
    expect(onSearchChange.mock.calls).toEqual([["ab"]]);
  });

  it.each(["clear", "switch", "unmount"])("drops a pending phrase on %s", (action) => {
    const { result, rerender, unmount, onSearchChange, type, tick } = setup();
    type("a");
    type("ab");
    if (action === "unmount") unmount();
    else if (action === "switch") rerender({ resetKey: "tab-2:s1" });
    else act(result.current.handleClearSearch);
    tick(500);
    expect(onSearchChange).not.toHaveBeenCalledWith("ab");
  });
});
