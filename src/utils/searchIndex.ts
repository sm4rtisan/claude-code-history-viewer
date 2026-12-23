import type { ClaudeMessage } from "../types";
import type { SearchFilterType, SearchMatch } from "../store/slices/types";
import { MessageSearchIndex, scanMessages, type SearchMessage } from "./searchText";

export const messageSearchIndex = new MessageSearchIndex();

interface Pending {
  id: number;
  query: string;
  filterType: SearchFilterType;
  finish: (hits: SearchMatch[] | null) => void;
}

interface CurrentIndex {
  messages: ClaudeMessage[];
  worker: Worker | null;
  ready: boolean;
  pending?: Pending;
}

let current: CurrentIndex | undefined;
let nextId = 0;

export function clearSearchIndex() {
  current?.worker?.terminate();
  current?.pending?.finish([]);
  current = undefined;
  messageSearchIndex.clear();
}

export function isSearchIndexReady() {
  return current?.ready || messageSearchIndex.isReady();
}

function workerFailed(index: CurrentIndex) {
  if (index !== current || !index.worker) return;
  index.worker.terminate();
  index.worker = null;
  index.ready = false;
  // Null requests a local retry. Superseded requests instead get an empty
  // result, which the store discards using its request and session guards.
  index.pending?.finish(null);
}

function sendQuery(index: CurrentIndex) {
  if (!index.ready || !index.pending) return;
  const { id, query, filterType } = index.pending;
  try {
    index.worker?.postMessage({ type: "search", id, query, filterType });
  } catch {
    workerFailed(index);
  }
}

function startIndex(messages: ClaudeMessage[]): CurrentIndex {
  const index: CurrentIndex = { messages, worker: null, ready: false };
  current = index;
  messageSearchIndex.clear();
  if (typeof Worker === "undefined") return index;
  try {
    const worker = new Worker(new URL("./searchWorker.ts", import.meta.url), {
      type: "module",
    });
    index.worker = worker;
    worker.onerror = worker.onmessageerror = () => workerFailed(index);
    worker.onmessage = ({ data }) => {
      if (current !== index || index.worker !== worker) return;
      if (data.type === "build-complete") {
        index.ready = true;
        sendQuery(index);
      } else if (data.type === "search-result" && index.pending?.id === data.id) {
        index.pending?.finish(data.results);
      }
    };
    const input = messages.map(
      ({ uuid, type, content, toolUse, toolUseResult, compactMetadata }: SearchMessage) =>
        ({ uuid, type, content, toolUse, toolUseResult, compactMetadata }),
    );
    worker.postMessage({ type: "build", messages: input });
  } catch {
    // Workers may be unavailable, or a message may not be cloneable.
    workerFailed(index);
  }
  return index;
}

/** The store owns one active query. While the worker starts, keep only
 * the latest edit. A changed message array is a different search scope,
 * even when its session path and the number of messages stayed the same. */
export async function searchLoadedMessages(
  messages: ClaudeMessage[],
  query: string,
  filterType: SearchFilterType,
  pageSize: number,
): Promise<SearchMatch[]> {
  if (current && current.messages !== messages) clearSearchIndex();
  if (messages.length <= pageSize) return scanMessages(messages, query, filterType);

  const index = current ?? startIndex(messages);
  if (index.worker) {
    index.pending?.finish([]);
    const hits = await new Promise<SearchMatch[] | null>((resolve) => {
      const id = ++nextId;
      const timer = setTimeout(() => workerFailed(index), 5_000);
      index.pending = {
        id, query, filterType,
        finish(value) {
          clearTimeout(timer);
          index.pending = undefined;
          resolve(value);
        },
      };
      sendQuery(index);
    });
    if (current !== index) return [];
    if (hits) return hits;
  }
  if (!messageSearchIndex.isReady()) messageSearchIndex.build(messages);
  return messageSearchIndex.search(query, filterType);
}

/** Compatibility for consumers that request individual occurrences.
 * The session UI navigates the grouped results directly. */
export const linearSearchMessages = (
  messages: ClaudeMessage[],
  query: string,
  filterType: SearchFilterType = "content",
): SearchMatch[] => {
  const results: SearchMatch[] = [];
  for (const hit of scanMessages(messages, query, filterType)) {
    for (let matchIndex = hit.matchCount - 1; matchIndex >= 0; matchIndex--) {
      results.push({ ...hit, matchIndex });
    }
  }
  return results;
};
