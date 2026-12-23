/**
 * useScrollNavigation Hook
 *
 * Manages scroll behavior and navigation in the message viewer.
 * Supports both DOM-based scrolling and virtualizer-based scrolling.
 */

import { useState, useEffect, useLayoutEffect, useCallback, useRef } from "react";
import type { OverlayScrollbarsComponentRef } from "overlayscrollbars-react";
import type { Virtualizer } from "@tanstack/react-virtual";
import { SCROLL_HIGHLIGHT_DELAY_MS } from "../types";
import { scrollBehavior } from "@/utils/motion";
import { rowScrollAlign } from "../helpers/rowScrollAlign";
import type { MessageUpdateKind } from "@/store/slices/messageSlice";

// Scroll behavior constants
const SCROLL_RETRY_DELAY_MS = 50;
const SCROLL_INIT_DELAY_MS = 100;
const SCROLL_THROTTLE_MS = 100;
const SCROLL_THRESHOLD_PX = 100;
const MIN_MESSAGES_FOR_SCROLL_BUTTONS = 5;
const SCROLL_BOTTOM_TOLERANCE_PX = 5;
const MAX_SCROLL_RETRY_ATTEMPTS = 3;
const EMPTY_MESSAGE_UUIDS: readonly string[] = [];

// A newly mounted row above a hit can grow before the new scrollHeight
// commits. The old maximum clips the virtualizer's adjustment near the end
// of a transcript. Recheck once after the measurement and layout paints.
function checkMatchAfterLayout(
  viewport: HTMLElement,
  getMark: () => Element | null,
  finish: () => void,
  smooth: boolean,
) {
  const input = new AbortController();
  const check = () => {
    input.abort();
    const mark = getMark();
    const box = mark?.getBoundingClientRect();
    const bounds = viewport.getBoundingClientRect();
    if (box && (box.top < bounds.top || box.bottom > bounds.bottom)) {
      mark?.scrollIntoView({ behavior: "auto", block: "center" });
    }
    finish();
  };
  // A previous prefix may still be scrolling as the next hit is measured.
  // Give a smooth scroll time to finish before a single visibility check.
  let frame: number | undefined;
  let timer: ReturnType<typeof setTimeout> | undefined;
  if (smooth) {
    timer = setTimeout(check, 500);
  } else {
    frame = requestAnimationFrame(() => {
      frame = requestAnimationFrame(check);
    });
  }
  const stop = () => {
    input.abort();
    if (frame !== undefined) cancelAnimationFrame(frame);
    clearTimeout(timer);
  };
  const onInput = () => {
    stop();
    finish();
  };
  for (const type of ["wheel", "touchstart", "pointerdown", "keydown"]) {
    viewport.addEventListener(type, onInput, { capture: true, passive: true, signal: input.signal });
  }
  return stop;
}

interface UseScrollNavigationOptions {
  scrollContainerRef: React.RefObject<OverlayScrollbarsComponentRef | null>;
  /** Stable across pagination. A new selection gets a new object, even on wrap. */
  currentMatch: { messageUuid: string; matchIndex: number } | null;
  messagesLength: number;
  selectedSessionId?: string;
  isLoading: boolean;
  /** Optional virtualizer instance for virtual scrolling */
  virtualizer?: Virtualizer<HTMLElement, Element> | null;
  /** Function to get scroll index for a UUID (handles group member resolution) */
  getScrollIndex?: (uuid: string) => number | null;
  /** Whether the scroll element is ready (OverlayScrollbars initialized) */
  scrollElementReady?: boolean;
  /** The virtual range already contains the whole transcript window. */
  allRowsMounted?: boolean;
  /** When set, skip auto-scroll-to-bottom so the target useEffect can scroll instead */
  targetMessageUuid?: string | null;
  /** The end of a historical window must not trigger live follow. */
  hasNewerMessages?: boolean;
  /** Reports whether the message viewport is close enough to live-follow new writes. */
  onNearBottomChange?: (nearBottom: boolean) => void;
  /** Chronological source UUIDs, before display filtering and row grouping. */
  messageUuids?: readonly string[];
  /** Only a live refresh may follow; older-page loads and filter reloads may not. */
  messageUpdateKind?: MessageUpdateKind;
}

interface UseScrollNavigationReturn {
  showScrollToTop: boolean;
  showScrollToBottom: boolean;
  scrollToTop: () => void;
  scrollToBottom: () => void;
  getScrollViewport: () => HTMLElement | null;
  /** Suppress edge pagination while a match is about to be revealed. */
  matchScrollPendingRef: React.RefObject<boolean>;
  /** Session ID for which scroll is ready (compare with current session) */
  scrollReadyForSessionId: string | null;
}

export const useScrollNavigation = ({
  scrollContainerRef,
  currentMatch,
  messagesLength,
  selectedSessionId,
  isLoading,
  virtualizer,
  getScrollIndex,
  scrollElementReady = false,
  allRowsMounted = false,
  targetMessageUuid,
  onNearBottomChange,
  hasNewerMessages = false,
  messageUuids = EMPTY_MESSAGE_UUIDS,
  messageUpdateKind = "replace",
}: UseScrollNavigationOptions): UseScrollNavigationReturn => {
  const [showScrollToBottom, setShowScrollToBottom] = useState(false);
  const [showScrollToTop, setShowScrollToTop] = useState(false);
  // 스크롤이 완료된 세션 ID (현재 세션과 비교하여 오버레이 표시 여부 결정)
  const [scrollReadyForSessionId, setScrollReadyForSessionId] = useState<string | null>(null);
  const matchScrollPendingRef = useRef(false);
  const bottomFrame = useRef<number | null>(null);
  const bottomRetry = useRef<ReturnType<typeof setTimeout> | null>(null);
  // Tracks whether user is near bottom for auto-scroll on new messages
  const isNearBottomRef = useRef(true);
  const lastReportedNearBottomRef = useRef<boolean | null>(null);
  const prevMessageUuidsRef = useRef<readonly string[]>(EMPTY_MESSAGE_UUIDS);

  // Helper to get the scroll viewport element
  const getScrollViewport = useCallback(() => {
    return scrollContainerRef.current?.osInstance()?.elements().viewport ?? null;
  }, [scrollContainerRef]);

  const reportNearBottom = useCallback(
    (nearWindowBottom: boolean) => {
      const nearBottom = nearWindowBottom && !hasNewerMessages;
      isNearBottomRef.current = nearBottom;
      if (lastReportedNearBottomRef.current === nearBottom) {
        return;
      }

      lastReportedNearBottomRef.current = nearBottom;
      onNearBottomChange?.(nearBottom);
    },
    [onNearBottomChange, hasNewerMessages],
  );

  // A delayed correction at the bottom of a *different* page looks like
  // scrolling forward and can fetch page after page before a match appears.
  const cancelBottomScroll = useCallback(() => {
    if (bottomFrame.current !== null) cancelAnimationFrame(bottomFrame.current);
    if (bottomRetry.current !== null) clearTimeout(bottomRetry.current);
    bottomFrame.current = null;
    bottomRetry.current = null;
  }, []);

  useLayoutEffect(() => cancelBottomScroll, [
    cancelBottomScroll, selectedSessionId, isLoading, scrollElementReady,
    currentMatch, targetMessageUuid, hasNewerMessages,
  ]);

  const scrollToBottom = useCallback(() => {
    cancelBottomScroll();
    const element = getScrollViewport();
    const virtual = !!virtualizer && messagesLength > 0;
    if (virtual) virtualizer.scrollToIndex(messagesLength - 1, { align: "end" });
    if (!element) return;

    // Virtual rows settle over several frames. Keep one cancellable retry
    // chain, including for browsers that need a second DOM scroll.
    const remaining = () => element.scrollHeight - element.clientHeight - element.scrollTop;
    const align = (pass: number) => {
      bottomRetry.current = null;
      if (getScrollViewport() !== element) return;
      if (pass === 0 || remaining() > SCROLL_BOTTOM_TOLERANCE_PX) {
        element.scrollTop = element.scrollHeight;
      }
      const retry = virtual
        ? pass === 0
        : pass < MAX_SCROLL_RETRY_ATTEMPTS && remaining() > SCROLL_BOTTOM_TOLERANCE_PX * 2;
      if (retry) {
        bottomRetry.current = setTimeout(() => align(pass + 1), SCROLL_RETRY_DELAY_MS);
      }
    };
    if (virtual) {
      bottomRetry.current = setTimeout(() => align(0), SCROLL_RETRY_DELAY_MS);
    } else {
      align(0);
    }
  }, [cancelBottomScroll, getScrollViewport, virtualizer, messagesLength]);

  // 맨 위로 스크롤하는 함수
  const scrollToTop = useCallback(() => {
    cancelBottomScroll();
    // Use virtualizer if available
    if (virtualizer) {
      virtualizer.scrollToIndex(0, { align: "start" });
      return;
    }

    // Fallback to DOM-based scrolling
    const viewport = getScrollViewport();
    if (viewport) {
      viewport.scrollTo({ top: 0, behavior: scrollBehavior() });
    }
  }, [cancelBottomScroll, getScrollViewport, virtualizer]);

  // 현재 매치된 하이라이트 텍스트로 스크롤 이동
  const scrollToHighlight = useCallback((matchUuid: string | null) => {
    if (!matchUuid) return;

    const messageSelector = `[data-message-uuid="${matchUuid}"]`;
    // Scope the highlight lookup to the TARGET message so a `current` mark on
    // another message (e.g. a deep-link target rendered simultaneously) can't
    // hijack the scroll. (#429)
    const findActiveHighlight = (root: ParentNode) =>
      root.querySelector(`${messageSelector} [data-search-highlight="current"]`);

    const viewport = getScrollViewport();

    // The whole message, when there is no highlight to aim at: centred, or
    // from its start when it is taller than the viewport (rowScrollAlign).
    const revealMessage = (root: HTMLElement) => {
      const messageElement = root.querySelector(messageSelector);
      if (!messageElement) return;
      messageElement.scrollIntoView({
        behavior: scrollBehavior(),
        block: rowScrollAlign(messageElement.getBoundingClientRect().height, root.clientHeight),
      });
    };

    // Never jump to the whole row first when the occurrence is mounted (#429).
    // WKWebView can drop a smooth scroll in the same frame that expanding
    // the match first causes overflow. Allow that layout to paint once.
    const mounted = viewport && findActiveHighlight(viewport);
    const index = !mounted && virtualizer && getScrollIndex ? getScrollIndex(matchUuid) : null;
    if (virtualizer && index !== null) {
      const rowHeight = virtualizer.measurementsCache[index]?.size ?? 0;
      virtualizer.scrollToIndex(index, { align: rowScrollAlign(rowHeight, viewport?.clientHeight ?? 0) });
    }

    return {
      waitForMount: index !== null,
      reveal: () => {
        // Measurement can replace the mark. Re-read it after the paint.
        const vp = getScrollViewport();
        if (!vp || (viewport && viewport !== vp)) return;
        const highlight = findActiveHighlight(vp);
        if (!highlight) {
          revealMessage(vp);
          return;
        }
        // Highlighting can expand a preview to several screens. On WebKit a
        // smooth scroll can finish at the old offset after a preceding row
        // resizes. Use the measured height of the expanded message.
        const height = virtualizer
          ? highlight.closest(messageSelector)?.getBoundingClientRect().height ?? 0
          : 0;
        const tall = rowScrollAlign(height, vp.clientHeight) === "start";
        const behavior = tall ? "auto" : scrollBehavior();
        highlight.scrollIntoView({ behavior, block: "center" });
        if (!tall && !virtualizer) return;
        return {
          viewport: vp,
          smooth: behavior === "smooth",
          getMark: () => getScrollViewport() === vp ? findActiveHighlight(vp) : null,
        };
      },
    };
  }, [getScrollViewport, virtualizer, getScrollIndex]);

  // Set the initial offset on the sized spacer first. Once the virtualizer
  // sees that scroll, reveal the tail without mounting the first viewport too.
  useEffect(() => {
    if (!scrollElementReady || !messagesLength || isLoading || !selectedSessionId ||
      scrollReadyForSessionId === selectedSessionId) return;
    if (targetMessageUuid || currentMatch || hasNewerMessages) {
      setScrollReadyForSessionId(selectedSessionId);
      return;
    }

    scrollToBottom();
    if (allRowsMounted) {
      setScrollReadyForSessionId(selectedSessionId);
      return;
    }
    const reveal = requestAnimationFrame(() => setScrollReadyForSessionId(selectedSessionId));
    return () => cancelAnimationFrame(reveal);
  }, [
    messagesLength, isLoading, selectedSessionId, scrollReadyForSessionId,
    scrollToBottom, scrollElementReady, allRowsMounted, targetMessageUuid, currentMatch, hasNewerMessages,
  ]);

  // A match can arrive before its page. Consume the request only once the
  // row is available, then let the reader page in either direction freely.
  const matchRevealed = useRef(false);
  useLayoutEffect(() => {
    matchRevealed.current = false;
  }, [currentMatch, selectedSessionId]);

  // Changing the page can deliver a scroll event from the old viewport
  // before the new virtual rows mount. Arm the guard before browser layout.
  useLayoutEffect(() => {
    if (!currentMatch || matchRevealed.current) return;
    const { messageUuid } = currentMatch;
    if (virtualizer && getScrollIndex && getScrollIndex(messageUuid) === null) return;

    matchScrollPendingRef.current = true;
    let cancelCheck: (() => void) | undefined;
    const finish = () => {
      matchRevealed.current = true;
      matchScrollPendingRef.current = false;
    };
    let correction: ReturnType<typeof setTimeout> | undefined;
    // The result page has committed. Start on the next frame and reserve
    // the settling delay for rows the virtualizer still needs to mount.
    let frame = requestAnimationFrame(() => {
      const target = scrollToHighlight(messageUuid);
      if (!target) return finish();
      const reveal = () => {
        const mark = target.reveal();
        if (!mark) return finish();
        // A smooth scroll must not block user paging while it animates.
        if (mark.smooth) finish();
        cancelCheck = checkMatchAfterLayout(mark.viewport, mark.getMark, finish, mark.smooth);
      };
      if (target.waitForMount) {
        correction = setTimeout(reveal, SCROLL_HIGHLIGHT_DELAY_MS);
      } else {
        frame = requestAnimationFrame(reveal);
      }
    });

    return () => {
      cancelCheck?.();
      matchScrollPendingRef.current = false;
      cancelAnimationFrame(frame);
      clearTimeout(correction);
    };
  }, [currentMatch, getScrollIndex, virtualizer, scrollToHighlight, selectedSessionId]);

  // 스크롤 이벤트 최적화 (쓰로틀링 적용)
  useEffect(() => {
    let throttleTimer: ReturnType<typeof setTimeout> | null = null;
    // Store reference to avoid race condition in cleanup
    let scrollElementRef: HTMLElement | null = null;

    const handleScroll = () => {
      // Update near-bottom ref immediately for accurate auto-scroll decisions
      const vp = getScrollViewport();
      if (vp) {
        reportNearBottom(
          vp.scrollHeight - vp.scrollTop - vp.clientHeight < SCROLL_THRESHOLD_PX
        );
      }

      if (throttleTimer) return;

      throttleTimer = setTimeout(() => {
        try {
          const viewport = getScrollViewport();
          if (viewport) {
            const { scrollTop, scrollHeight, clientHeight } = viewport;
            const isNearBottom = scrollHeight - scrollTop - clientHeight < SCROLL_THRESHOLD_PX;
            const isNearTop = scrollTop < SCROLL_THRESHOLD_PX;
            reportNearBottom(isNearBottom);
            setShowScrollToBottom(!isNearBottom && messagesLength > MIN_MESSAGES_FOR_SCROLL_BUTTONS);
            setShowScrollToTop(!isNearTop && messagesLength > MIN_MESSAGES_FOR_SCROLL_BUTTONS);
          }
        } catch (error) {
          console.error("Scroll handler error:", error);
        }
        throttleTimer = null;
      }, SCROLL_THROTTLE_MS);
    };

    // Delay to ensure OverlayScrollbars is initialized
    const timer = setTimeout(() => {
      scrollElementRef = getScrollViewport();
      if (scrollElementRef) {
        scrollElementRef.addEventListener("scroll", handleScroll, { passive: true });
        handleScroll();
      }
    }, SCROLL_INIT_DELAY_MS);

    return () => {
      clearTimeout(timer);
      if (throttleTimer) {
        clearTimeout(throttleTimer);
      }
      // Use stored reference to avoid race condition
      if (scrollElementRef) {
        scrollElementRef.removeEventListener("scroll", handleScroll);
      }
    };
  }, [messagesLength, getScrollViewport, reportNearBottom]);

  // A new session establishes its own source window and near-bottom state.
  useEffect(() => {
    prevMessageUuidsRef.current = EMPTY_MESSAGE_UUIDS;
    lastReportedNearBottomRef.current = null;
    reportNearBottom(true);
  }, [selectedSessionId, reportNearBottom]);

  // Auto-scroll to bottom when new messages arrive and user was already at bottom
  useEffect(() => {
    const previous = prevMessageUuidsRef.current;
    prevMessageUuidsRef.current = messageUuids;

    // A latest-N refresh can evict the head and grow, retain, or shrink the
    // rendered row count. Prove a new source suffix after the old tail instead
    // of inferring prepend from the head or append from virtual-row growth.
    // Retained-tail overlap also rejects deletion and reordered old messages.
    const previousTail = previous.at(-1);
    const nextTail = messageUuids.at(-1);
    const previousTailIndex = previousTail ? messageUuids.indexOf(previousTail) : -1;
    const hasNewTail =
      previousTailIndex >= 0 &&
      previousTailIndex < messageUuids.length - 1 &&
      nextTail !== undefined &&
      !previous.includes(nextTail);

    if (
      messageUpdateKind === "tail-refresh" &&
      hasNewTail &&
      messagesLength > 0 &&
      isNearBottomRef.current &&
      !targetMessageUuid &&
      scrollReadyForSessionId === selectedSessionId
    ) {
      const rafId = requestAnimationFrame(scrollToBottom);
      bottomFrame.current = rafId;
      return () => cancelAnimationFrame(rafId);
    }
  }, [messageUuids, messageUpdateKind, messagesLength, scrollToBottom, scrollReadyForSessionId, selectedSessionId, targetMessageUuid]);

  return {
    showScrollToTop,
    showScrollToBottom,
    scrollToTop,
    scrollToBottom,
    getScrollViewport,
    matchScrollPendingRef,
    scrollReadyForSessionId,
  };
};
