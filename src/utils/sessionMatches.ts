import type { SearchMatch } from "@/store/slices/types";

export type SessionSearchHit = Pick<SearchMatch, "messageUuid" | "messageIndex" | "matchCount">;

/** Session search returns one group per matching message, newest first. A
 * repeated character in a tool output must not allocate millions of objects. */
export function groupedMatches(hits: SessionSearchHit[]): SearchMatch[] {
  let end = 0;
  return hits.map(({ messageUuid, messageIndex, matchCount }) => {
    end += matchCount;
    return { messageUuid, messageIndex, matchCount, matchIndex: matchCount - 1, end };
  });
}

export function occurrenceCount(matches: SearchMatch[]): number {
  return matches.at(-1)?.end ?? matches.length;
}

/** Local searches still store individual occurrences. For grouped results,
 * find the first group ending after the requested position. Within a
 * message we navigate from the last occurrence back to the first. */
export function occurrenceAt(matches: SearchMatch[], index: number): SearchMatch | undefined {
  if (index < 0 || index >= occurrenceCount(matches)) return undefined;
  if (matches[0]?.end === undefined) return matches[index];
  let lo = 0;
  let hi = matches.length;
  while (lo < hi) {
    const mid = Math.floor((lo + hi) / 2);
    if ((matches[mid]?.end ?? 0) <= index) lo = mid + 1;
    else hi = mid;
  }
  const group = matches[lo];
  if (group?.end === undefined) return undefined;
  return { ...group, matchIndex: group.end - index - 1 };
}

/** Keep the same occurrence when newer matches shift the position counter.
 * A removed hit falls back to the newest one without moving the viewport. */
export function retainedOccurrenceIndex(matches: SearchMatch[], active?: SearchMatch): number {
  if (!matches.length) return -1;
  if (!active) return 0;
  const group = matches.find((match) => match.messageUuid === active.messageUuid);
  if (group?.end === undefined) return 0;
  return group.end - 1 - Math.min(active.matchIndex, group.matchCount - 1);
}
