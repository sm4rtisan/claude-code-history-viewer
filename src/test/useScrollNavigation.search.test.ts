import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import type { Mock } from "vitest";
import { renderHook } from "@testing-library/react";
import type { RefObject } from "react";
import type { OverlayScrollbarsComponentRef } from "overlayscrollbars-react";
import type { Virtualizer } from "@tanstack/react-virtual";
import { useScrollNavigation } from "@/components/MessageViewer/hooks/useScrollNavigation";

// Builds a fake OverlayScrollbars ref whose viewport is a real DOM node we
// control, so getScrollViewport() resolves to it.
function makeScrollRef(
  viewport: HTMLElement
): RefObject<OverlayScrollbarsComponentRef | null> {
  return {
    current: {
      osInstance: () => ({
        elements: () => ({ viewport }),
      }),
    },
  } as unknown as RefObject<OverlayScrollbarsComponentRef | null>;
}

function makeVirtualizer(
  scrollToIndex: Mock,
  measurementsCache: { size: number }[] = []
): Virtualizer<HTMLElement, Element> {
  return { scrollToIndex, measurementsCache } as unknown as Virtualizer<HTMLElement, Element>;
}

// A viewport of a given height (jsdom lays nothing out). 379px is the mobile
// transcript viewport at 390x844 once the controls lane is reserved (#779).
function makeViewport(clientHeight = 0): HTMLElement {
  const viewport = document.createElement("div");
  Object.defineProperty(viewport, "clientHeight", { configurable: true, value: clientHeight });
  return viewport;
}

// A rendered message of a given height with no highlight inside it.
function makeMessage(uuid: string, height: number): { message: HTMLElement; scrollIntoView: Mock } {
  const message = document.createElement("div");
  message.setAttribute("data-message-uuid", uuid);
  message.getBoundingClientRect = () => ({ height }) as DOMRect;
  const scrollIntoView = vi.fn();
  message.scrollIntoView = scrollIntoView;
  return { message, scrollIntoView };
}

// A message container with an active-highlight <mark> inside it, mirroring the
// real DOM: [data-message-uuid] wraps the highlighted text.
function makeMessageWithHighlight(uuid: string): {
  message: HTMLElement;
  markScrollIntoView: Mock;
} {
  const message = document.createElement("div");
  message.setAttribute("data-message-uuid", uuid);
  const mark = document.createElement("mark");
  mark.setAttribute("data-search-highlight", "current");
  const markScrollIntoView = vi.fn();
  mark.scrollIntoView = markScrollIntoView;
  message.appendChild(mark);
  return { message, markScrollIntoView };
}

describe("useScrollNavigation — search scroll (#429)", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.runOnlyPendingTimers();
    vi.useRealTimers();
  });

  it("scrolls straight to the active highlight without a message-level jump when it is already rendered", () => {
    const viewport = document.createElement("div");
    const { message, markScrollIntoView } = makeMessageWithHighlight("msg-1");
    viewport.appendChild(message);

    const scrollToIndex = vi.fn();

    renderHook(() =>
      useScrollNavigation({
        scrollContainerRef: makeScrollRef(viewport),
        currentMatch: { messageUuid: "msg-1", matchIndex: 2 },
        messagesLength: 10,
        isLoading: false,
        virtualizer: makeVirtualizer(scrollToIndex),
        getScrollIndex: () => 5,
        scrollElementReady: false, // disables the unrelated scroll-to-bottom effect
      })
    );

    vi.runAllTimers();

    // The whole point of the fix: no double-jump. We go directly to the
    // occurrence and never ask the virtualizer to bring the message into view.
    expect(scrollToIndex).not.toHaveBeenCalled();
    expect(markScrollIntoView).toHaveBeenCalledWith({
      behavior: "smooth",
      block: "center",
    });
  });

  it("lets a newly scrollable viewport paint once, then reveals the current mark exactly once", () => {
    const viewport = makeViewport(571);
    const original = makeMessageWithHighlight("last");
    viewport.append(original.message);
    const scrollToIndex = vi.fn();
    const { result } = renderHook(() => useScrollNavigation({
      scrollContainerRef: makeScrollRef(viewport),
      currentMatch: { messageUuid: "last", matchIndex: 0 },
      messagesLength: 4,
      isLoading: false,
      virtualizer: makeVirtualizer(scrollToIndex),
      getScrollIndex: () => 3,
    }));

    // A short transcript can overflow for the first time as the hit expands.
    vi.advanceTimersToNextFrame();
    expect(original.markScrollIntoView).not.toHaveBeenCalled();
    expect(result.current.matchScrollPendingRef.current).toBe(true);
    const measured = makeMessageWithHighlight("last");
    viewport.replaceChildren(measured.message);
    vi.advanceTimersToNextFrame();
    expect(result.current.matchScrollPendingRef.current).toBe(false);
    vi.runAllTimers();
    expect(measured.markScrollIntoView).toHaveBeenCalledOnce();
    expect(original.markScrollIntoView).not.toHaveBeenCalled();
    expect(scrollToIndex).not.toHaveBeenCalled();
  });

  it("cancels a painted highlight when the user clears the search before the next frame", () => {
    const viewport = makeViewport(571);
    const row = makeMessageWithHighlight("old");
    viewport.append(row.message);
    const { rerender, result } = renderHook(
      ({ searching }) => useScrollNavigation({
        scrollContainerRef: makeScrollRef(viewport),
        currentMatch: searching ? { messageUuid: "old", matchIndex: 0 } : null,
        messagesLength: 4,
        isLoading: false,
      }),
      { initialProps: { searching: true } },
    );

    vi.advanceTimersToNextFrame();
    rerender({ searching: false });
    vi.runAllTimers();
    expect(row.markScrollIntoView).not.toHaveBeenCalled();
    expect(result.current.matchScrollPendingRef.current).toBe(false);
  });

  it("falls back to the virtualizer when the target highlight is not yet rendered", () => {
    const viewport = document.createElement("div"); // no highlight inside
    const scrollToIndex = vi.fn();

    renderHook(() =>
      useScrollNavigation({
        scrollContainerRef: makeScrollRef(viewport),
        currentMatch: { messageUuid: "msg-2", matchIndex: 0 },
        messagesLength: 10,
        isLoading: false,
        virtualizer: makeVirtualizer(scrollToIndex),
        getScrollIndex: () => 7,
        scrollElementReady: false,
      })
    );

    vi.runAllTimers();

    expect(scrollToIndex).toHaveBeenCalledWith(7, { align: "center" });
  });

  it("guards pagination until the virtual match is revealed, including the second measurement", () => {
    const viewport = makeViewport(500);
    const scrollToIndex = vi.fn();
    const { result } = renderHook(() => useScrollNavigation({
      scrollContainerRef: makeScrollRef(viewport),
      currentMatch: { messageUuid: "in-middle", matchIndex: 0 },
      messagesLength: 200,
      isLoading: false,
      virtualizer: makeVirtualizer(scrollToIndex),
      getScrollIndex: () => 100,
    }));

    expect(result.current.matchScrollPendingRef.current).toBe(true);
    // As soon as the new page can paint, get the virtual row on screen.
    vi.advanceTimersToNextFrame();
    expect(scrollToIndex).toHaveBeenCalledOnce();
    expect(result.current.matchScrollPendingRef.current).toBe(true);
    const row = makeMessageWithHighlight("in-middle");
    viewport.appendChild(row.message);
    vi.advanceTimersByTime(100);
    expect(row.markScrollIntoView).toHaveBeenCalledOnce();
    expect(result.current.matchScrollPendingRef.current).toBe(false);
  });

  it("waits for the result page and then leaves later manual paging alone", () => {
    const viewport = makeViewport(500);
    const scrollContainerRef = makeScrollRef(viewport);
    const scrollToIndex = vi.fn();
    const virtualizer = makeVirtualizer(scrollToIndex);
    const request = { messageUuid: "requested", matchIndex: 0 };
    const { rerender, result } = renderHook(
      ({ row, selection }: { row: number | null; selection: typeof request }) => useScrollNavigation({
        scrollContainerRef,
        currentMatch: selection,
        messagesLength: 200,
        isLoading: false,
        virtualizer,
        getScrollIndex: () => row,
      }),
      { initialProps: { row: null as number | null, selection: request } },
    );
    vi.runAllTimers();
    expect(scrollToIndex).not.toHaveBeenCalled();
    rerender({ row: 99, selection: request });
    vi.runAllTimers();
    expect(scrollToIndex).toHaveBeenCalledOnce();

    // A user scroll appended, prepended, and finally replaced the page.
    for (const row of [99, 299, null, 99]) {
      rerender({ row, selection: request });
      expect(result.current.matchScrollPendingRef.current).toBe(false);
      vi.runAllTimers();
    }
    expect(scrollToIndex).toHaveBeenCalledOnce();

    rerender({ row: 99, selection: { ...request } });
    vi.runAllTimers();
    expect(scrollToIndex).toHaveBeenCalledTimes(2);
  });

  it("discards a pending second scroll when the search is cleared as a row mounts", () => {
    const viewport = makeViewport(500);
    const scrollContainerRef = makeScrollRef(viewport);
    const scrollToIndex = vi.fn();
    const virtualizer = makeVirtualizer(scrollToIndex);
    const { rerender, result } = renderHook(
      ({ uuid }: { uuid: string | null }) => useScrollNavigation({
        scrollContainerRef,
        currentMatch: uuid ? { messageUuid: uuid, matchIndex: 0 } : null,
        messagesLength: 200,
        isLoading: false,
        virtualizer,
        getScrollIndex: () => 7,
      }),
      { initialProps: { uuid: "old-hit" } as { uuid: string | null } },
    );
    vi.advanceTimersByTime(100);
    expect(scrollToIndex).toHaveBeenCalledTimes(1);

    const row = makeMessage("old-hit", 200);
    viewport.appendChild(row.message);
    rerender({ uuid: null });
    expect(result.current.matchScrollPendingRef.current).toBe(false);
    vi.runAllTimers();
    expect(row.scrollIntoView).not.toHaveBeenCalled();
  });

  it("does not let another message's highlight hijack the scroll (scopes to matchUuid)", () => {
    // A `current` highlight exists, but it belongs to a DIFFERENT message than
    // the one we're navigating to (e.g. a deep-link target rendered alongside).
    const viewport = document.createElement("div");
    const { message: foreign, markScrollIntoView: foreignScroll } =
      makeMessageWithHighlight("other-msg");
    viewport.appendChild(foreign);

    const scrollToIndex = vi.fn();

    renderHook(() =>
      useScrollNavigation({
        scrollContainerRef: makeScrollRef(viewport),
        currentMatch: { messageUuid: "msg-2", matchIndex: 0 }, // target is NOT the message holding the mark
        messagesLength: 10,
        isLoading: false,
        virtualizer: makeVirtualizer(scrollToIndex),
        getScrollIndex: () => 7,
        scrollElementReady: false,
      })
    );

    vi.runAllTimers();

    // Must ignore the foreign highlight and use the virtualizer for the target.
    expect(foreignScroll).not.toHaveBeenCalled();
    expect(scrollToIndex).toHaveBeenCalledWith(7, { align: "center" });
  });
});

describe("useScrollNavigation — rows taller than the viewport (#779)", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.runOnlyPendingTimers();
    vi.useRealTimers();
  });

  const renderSearch = (viewport: HTMLElement, scrollToIndex: Mock, rowSize: number) =>
    renderHook(() =>
      useScrollNavigation({
        scrollContainerRef: makeScrollRef(viewport),
        currentMatch: { messageUuid: "msg-2", matchIndex: 0 },
        messagesLength: 10,
        isLoading: false,
        virtualizer: makeVirtualizer(scrollToIndex, Object.assign([], { 7: { size: rowSize } })),
        getScrollIndex: () => 7,
        scrollElementReady: false,
      })
    );

  it.each([
    { measured: 379, behavior: "smooth" },
    { measured: 3133, behavior: "auto" },
  ])("uses the measured row height ($measured) when centering a highlighted hit", ({ measured, behavior }) => {
    const viewport = makeViewport(379);
    const { message, markScrollIntoView } = makeMessageWithHighlight("msg-2");
    message.getBoundingClientRect = () => ({ height: measured }) as DOMRect;
    // A row with an ordinary preview can expand to several screens of text
    // when search mounts the highlight. Its estimate is still 200px.
    const scrollToIndex = vi.fn(() => viewport.appendChild(message));
    renderSearch(viewport, scrollToIndex, 200);
    vi.runAllTimers();

    expect(scrollToIndex).toHaveBeenCalledOnce();
    expect(markScrollIntoView).toHaveBeenCalledExactlyOnceWith({ behavior, block: "center" });
  });

  it.each([
    { action: "drift", calls: 2 },
    { action: "in view", calls: 1 },
    { action: "wheel", calls: 1 },
    { action: "touchstart", calls: 1 },
    { action: "pointerdown", calls: 1 },
    { action: "keydown", calls: 1 },
    { action: "unmount", calls: 1 },
  ])("rechecks an expanded match after the virtual rows above resize ($action)", ({ action, calls }) => {
    const viewport = makeViewport(571);
    viewport.getBoundingClientRect = () => ({ top: 201, bottom: 772, height: 571 }) as DOMRect;
    const { message, markScrollIntoView } = makeMessageWithHighlight("msg-2");
    message.getBoundingClientRect = () => ({ height: 3133 }) as DOMRect;
    const mark = message.querySelector("mark")!;
    let top = 476;
    mark.getBoundingClientRect = () => ({ top, bottom: top + 19, height: 19 }) as DOMRect;
    viewport.appendChild(message);
    const view = renderSearch(viewport, vi.fn(), 200);
    vi.advanceTimersToNextFrame();
    vi.advanceTimersToNextFrame();
    expect(markScrollIntoView).toHaveBeenCalledOnce();

    // The app scrolled to this match. The newly mounted preceding row now
    // grows, and the old maximum scrollTop clips the list's adjustment.
    vi.advanceTimersToNextFrame();
    if (action !== "in view") top = 979;
    if (action === "unmount") view.unmount();
    else viewport.dispatchEvent(new Event(action));
    vi.runAllTimers();
    expect(markScrollIntoView).toHaveBeenCalledTimes(calls);
    expect(view.result.current.matchScrollPendingRef.current).toBe(false);
  });

  it.each(["late shift", "wheel", "unmount", "in view"])(
    "checks the settled position after a smooth search scroll (%s)",
    (action) => {
      const viewport = makeViewport(571);
      viewport.getBoundingClientRect = () => ({ top: 201, bottom: 772, height: 571 }) as DOMRect;
      const { message, markScrollIntoView } = makeMessageWithHighlight("msg-2");
      message.getBoundingClientRect = () => ({ height: 380 }) as DOMRect;
      const mark = message.querySelector("mark")!;
      let top = 476;
      mark.getBoundingClientRect = () => ({ top, bottom: top + 19, height: 19 }) as DOMRect;
      viewport.appendChild(message);
      const view = renderSearch(viewport, vi.fn(), 200);
      vi.advanceTimersByTime(150);
      expect(markScrollIntoView).toHaveBeenCalledOnce();
      expect(view.result.current.matchScrollPendingRef.current).toBe(false);

      // An earlier prefix moved the virtual window as this hit was centering.
      if (action !== "in view") top = -1735;
      if (action === "unmount") view.unmount();
      if (action === "wheel") viewport.dispatchEvent(new Event("wheel"));
      vi.runAllTimers();
      expect(markScrollIntoView).toHaveBeenCalledTimes(action === "late shift" ? 2 : 1);
      if (action === "late shift") {
        expect(markScrollIntoView).toHaveBeenLastCalledWith({ behavior: "auto", block: "center" });
      }
    },
  );

  it("brings an unrendered row taller than the viewport in from its start", () => {
    const scrollToIndex = vi.fn();
    renderSearch(makeViewport(379), scrollToIndex, 475);
    vi.runAllTimers();

    expect(scrollToIndex).toHaveBeenCalledWith(7, { align: "start" });
  });

  it("still centres an unrendered row that fits the viewport", () => {
    const scrollToIndex = vi.fn();
    renderSearch(makeViewport(379), scrollToIndex, 200);
    vi.runAllTimers();

    expect(scrollToIndex).toHaveBeenCalledWith(7, { align: "center" });
  });

  it.each([
    ["taller than the viewport, from its start", 475, "start"],
    ["that fits the viewport, centred", 200, "center"],
  ])("shows a rendered message without a highlight %s", (_label, height, block) => {
    const viewport = makeViewport(379);
    const rendered = makeMessage("msg-2", height);
    // The virtualizer renders the row; it holds no highlight to aim at.
    const scrollToIndex = vi.fn(() => {
      viewport.appendChild(rendered.message);
    });
    renderSearch(viewport, scrollToIndex, height);
    vi.runAllTimers();

    expect(rendered.scrollIntoView).toHaveBeenCalledWith({ behavior: "smooth", block });
  });
});
