/**
 * useMessageVirtualization Hook
 *
 * Provides virtual scrolling capabilities for the message viewer
 * using @tanstack/react-virtual.
 */

import { useMemo, useCallback, useLayoutEffect, useRef } from "react";
import { defaultRangeExtractor, useVirtualizer, type Range, type VirtualItem } from "@tanstack/react-virtual";
import { useTranscriptWheelBoundary, useTranscriptWheelTransaction } from "./useTranscriptWheelTransaction";
import type { ClaudeMessage } from "../../../types";
import type {
  FlattenedMessage,
  AgentTaskGroupResult,
  AgentProgressGroupResult,
  TaskOperationGroupResult,
} from "../types";
import {
  flattenMessageTree,
  buildUuidToIndexMap,
  findGroupLeaderIndex,
} from "../helpers/flattenMessageTree";
import {
  estimateMessageHeight,
  VIRTUALIZER_OVERSCAN,
  MIN_ROW_HEIGHT,
} from "../helpers/heightEstimation";

// Tall rows can put many screens of Markdown outside the viewport. Keep two
// ranges on each side, with at least four neighbours for scroll corrections.
// Preserve the full buffer for short lists, which can mount in a single pass.
function transcriptRange(range: Range): number[] {
  const visible = range.endIndex - range.startIndex + 1;
  const overscan = Math.max(4, visible * 2);
  // A shrinking list can leave a logical offset past the new end. The last
  // row alone cannot tell us how far back the browser clamped the viewport.
  const atLastRow = range.startIndex === range.count - 1;
  if (atLastRow || range.count <= 2 * range.overscan + 1 || overscan >= range.overscan) {
    return defaultRangeExtractor(range);
  }
  return defaultRangeExtractor({ ...range, overscan });
}

interface UseMessageVirtualizationOptions {
  messages: ClaudeMessage[];
  agentTaskGroups: Map<string, AgentTaskGroupResult>;
  agentTaskMemberUuids: Set<string>;
  agentProgressGroups: Map<string, AgentProgressGroupResult>;
  agentProgressMemberUuids: Set<string>;
  taskOperationGroups: Map<string, TaskOperationGroupResult>;
  taskOperationMemberUuids: Set<string>;
  getScrollElement: () => HTMLElement | null;
  /** Message UUIDs to hide (only applied when in capture mode) */
  hiddenMessageIds?: string[];
  /** Whether capture mode is active */
  isCaptureMode?: boolean;
  /** Whether the viewer is currently showing a subagent session. */
  isInSubagent?: boolean;
  /** Rows that render highlighted text instead of their normal preview. */
  matchedUuids?: ReadonlySet<string>;
  /** Height before the virtual list inside the same scroll viewport. */
  scrollMargin?: number;
  /** Called once after a whole owned wheel batch physically released. */
  onWheelRelease?: () => void;
}

interface UseMessageVirtualizationReturn {
  virtualizer: ReturnType<typeof useVirtualizer<HTMLElement, Element>>;
  flattenedMessages: FlattenedMessage[];
  uuidToIndexMap: Map<string, number>;
  virtualRows: VirtualItem[];
  totalSize: number;
  /** Scroll to a specific message by UUID */
  scrollToMessage: (uuid: string) => void;
  /** Get index for a UUID (handles group member -> leader resolution) */
  getScrollIndex: (uuid: string) => number | null;
  /** Offset that row transforms should subtract from `virtualRow.start`. */
  rowTranslateOffset: number;
}

export const useMessageVirtualization = ({
  messages,
  agentTaskGroups,
  agentTaskMemberUuids,
  agentProgressGroups,
  agentProgressMemberUuids,
  taskOperationGroups,
  taskOperationMemberUuids,
  getScrollElement,
  hiddenMessageIds,
  isCaptureMode = false,
  isInSubagent = false,
  matchedUuids,
  scrollMargin = 0,
  onWheelRelease,
}: UseMessageVirtualizationOptions): UseMessageVirtualizationReturn => {
  // With capture off, an absent or newly allocated list of hidden IDs
  // must not invalidate every row and the UUID index on each render.
  const effectiveHiddenIds = isCaptureMode ? hiddenMessageIds : undefined;
  const { flattenedMessages, projectionId } = useMemo(
    () => {
      const start = import.meta.env.DEV ? performance.now() : 0;
      const rows = flattenMessageTree({
        messages,
        agentTaskGroups,
        agentTaskMemberUuids,
        agentProgressGroups,
        agentProgressMemberUuids,
        taskOperationGroups,
        taskOperationMemberUuids,
        hiddenMessageIds: effectiveHiddenIds,
      });
      if (import.meta.env.DEV && messages.length > 0) {
        console.debug(`[useMessageVirtualization] flattenMessageTree: ${messages.length} → ${rows.length} items (${effectiveHiddenIds?.length ?? 0} hidden), ${(performance.now() - start).toFixed(1)}ms`);
      }
      return { flattenedMessages: rows, projectionId: {} };
    },
    [
      messages,
      agentTaskGroups,
      agentTaskMemberUuids,
      agentProgressGroups,
      agentProgressMemberUuids,
      taskOperationGroups,
      taskOperationMemberUuids,
      effectiveHiddenIds,
    ]
  );

  // UUID to index map for quick lookups
  const uuidToIndexMap = useMemo(
    () => buildUuidToIndexMap(flattenedMessages),
    [flattenedMessages]
  );

  // Height estimation function
  const estimateSize = useCallback(
    (index: number) => {
      const item = flattenedMessages[index];
      if (!item) return MIN_ROW_HEIGHT;
      return estimateMessageHeight(item, isInSubagent);
    },
    [flattenedMessages, isInSubagent]
  );

  const getItemKey = useCallback(
    (index: number) => {
      const item = flattenedMessages[index];
      if (!item) return index;

      if (item.type === "message") {
        return item.message.uuid;
      }

      if (item.type === "date-divider") {
        return `date-divider:${item.timestamp}:${index}`;
      }

      return `hidden:${item.hiddenUuids[0] ?? index}:${item.hiddenCount}`;
    },
    [flattenedMessages]
  );

  // Keep the same lifetime as the rows without retaining the old messages
  // in a scheduled wheel callback. These two modes also affect row layout.
  const wheelOwner = useMemo(
    () => ({ projectionId, isCaptureMode, isInSubagent }),
    [projectionId, isCaptureMode, isInSubagent]
  );
  const wheelTransaction = useTranscriptWheelTransaction(wheelOwner, onWheelRelease);
  const virtualizer = useVirtualizer({
    count: flattenedMessages.length,
    getScrollElement,
    estimateSize,
    getItemKey,
    overscan: VIRTUALIZER_OVERSCAN,
    rangeExtractor: transcriptRange,
    scrollMargin,
    observeElementOffset: wheelTransaction.observeOffset,
    scrollToFn: wheelTransaction.scrollToFn,
    // Owned transactions quiet their own notifications; native input must stay synchronous.
    useFlushSync: true,
    // Consume layout measurements before paint. Deferring RO to another rAF
    // leaves newly mounted rows at estimated positions during wheel scrolling.
    useAnimationFrameWithResizeObserver: false,
    // Enable dynamic measurement
    measureElement: (element) => {
      if (!element) return MIN_ROW_HEIGHT;
      // Group members render with height:0 and aria-hidden - respect that
      if (element.getAttribute("aria-hidden") === "true") return 0;
      const height = element.getBoundingClientRect().height;
      return height > 0 ? height : MIN_ROW_HEIGHT;
    },
  });

  const virtualRows = virtualizer.getVirtualItems();
  const totalSize = virtualizer.getTotalSize();
  // Copy render values now: ref/RO delivery during commit can change core caches.
  const committedRows = virtualRows.map(({ key, index, start, size, end }) => ({ key, index, start, size, end }));
  useLayoutEffect(() => {
    wheelTransaction.committed.current = {
      instance: virtualizer,
      element: virtualizer.scrollElement,
      owner: wheelOwner,
      count: flattenedMessages.length,
      margin: scrollMargin,
      totalSize,
      rectWidth: virtualizer.scrollRect?.width,
      rectHeight: virtualizer.scrollRect?.height,
      rows: committedRows,
    };
  });

  const mountedRowKeys = useRef(new WeakMap<Element, VirtualItem["key"]>());
  const measuredCount = useRef(flattenedMessages.length);
  const measuredMatches = useRef(matchedUuids);
  useTranscriptWheelBoundary(virtualizer, wheelTransaction);
  useLayoutEffect(() => {
    const countChanged = measuredCount.current !== flattenedMessages.length;
    measuredCount.current = flattenedMessages.length;
    // A commit that changed the row count (an earlier page prepended) mounts
    // the pre-restore range: the viewer's anchor restore, a layout effect
    // after this one, scrolls it away by a direct scrollTop write core sees
    // only at the next scroll event. Measuring here re-renders that range, and
    // rows it newly mounts are measured against the stale offset: their deltas
    // go uncompensated and push the restored row off screen until the
    // restore's next pass. Leave them unmarked; rows still mounted after the
    // restore are reconciled then.
    if (countChanged && virtualizer.isScrolling && !wheelTransaction.active.current) return;
    const previousMatches = measuredMatches.current;
    measuredMatches.current = matchedUuids;
    const measurements: { index: number; height: number }[] = [];
    for (const [key, node] of virtualizer.elementsCache) {
      const index = virtualizer.indexFromElement(node);
      // A removed/reindexed node must not resize the new occupant of its index.
      if (!node.isConnected || !Number.isInteger(index) || index < 0 ||
          index >= virtualizer.options.count || virtualizer.options.getItemKey(index) !== key) continue;
      // Switching Markdown/previews to highlighted text can resize many
      // mounted rows at once. Reconcile just those changes in one layout
      // pass, before observer callbacks mount another range mid-delivery.
      const mounted = mountedRowKeys.current.get(node) === key;
      const highlightChanged = mounted && previousMatches !== matchedUuids &&
        typeof key === "string" && previousMatches?.has(key) !== matchedUuids?.has(key);
      if (mounted && !highlightChanged) continue;
      mountedRowKeys.current.set(node, key);
      // Idle refs already measure synchronously. During wheel scrolling core
      // skips that read; reconcile each new node/key once before paint instead
      // of waiting for RO (and another estimated range to mount).
      if (virtualizer.isScrolling || highlightChanged) {
        measurements.push({ index, height: virtualizer.options.measureElement(node, undefined, virtualizer) });
      }
    }
    if (measurements.length === 0) return;

    // resizeItem retains core's anchor adjustments. Layout-effect updates are
    // already committed before paint; don't ask the React adapter to flushSync
    // reentrantly inside this commit. Restore normal scroll/RO notification.
    const onChange = virtualizer.options.onChange;
    virtualizer.setOptions({ ...virtualizer.options, onChange: instance => onChange(instance, false) });
    try {
      for (const { index, height } of measurements) {
        virtualizer.resizeItem(index, height);
        // Async notifications leave starts stale while core advances scrollOffset.
        // Recompute before the next resize so its anchor decision uses the same frame.
        virtualizer.getTotalSize();
      }
    } finally {
      virtualizer.setOptions({ ...virtualizer.options, onChange });
    }
  });

  // Get scroll index for a UUID (resolves group members to their leaders)
  const getScrollIndex = useCallback(
    (uuid: string): number | null => {
      // Direct lookup
      const directIndex = uuidToIndexMap.get(uuid);
      if (directIndex !== undefined) {
        const item = flattenedMessages[directIndex];
        // If this is a group member, find the leader instead
        if (item?.type === "message" && (item.isGroupMember || item.isProgressGroupMember || item.isTaskOperationGroupMember)) {
          const leaderIndex = findGroupLeaderIndex(
            uuid,
            flattenedMessages,
            agentTaskGroups,
            agentProgressGroups,
            taskOperationGroups
          );
          return leaderIndex ?? directIndex;
        }
        return directIndex;
      }
      return null;
    },
    [
      uuidToIndexMap,
      flattenedMessages,
      agentTaskGroups,
      agentProgressGroups,
      taskOperationGroups,
    ]
  );

  // Scroll to message by UUID
  const scrollToMessage = useCallback(
    (uuid: string) => {
      const index = getScrollIndex(uuid);
      if (index !== null) {
        virtualizer.scrollToIndex(index, { align: "center" });
      }
    },
    [getScrollIndex, virtualizer]
  );

  return {
    virtualizer,
    flattenedMessages,
    uuidToIndexMap,
    virtualRows,
    totalSize,
    scrollToMessage,
    getScrollIndex,
    rowTranslateOffset: scrollMargin,
  };
};
