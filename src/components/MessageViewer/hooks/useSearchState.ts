/**
 * useSearchState Hook
 *
 * Manages search input state with deferred updates for performance.
 */

import { useState, useEffect, useLayoutEffect, useCallback, useDeferredValue, useRef } from "react";
import { SEARCH_MIN_CHARS } from "../types";

// A paged find can return thousands of matches for every prefix. Wait for
// a brief pause between keys without delaying a paste or explicit submit.
const MIN_PAUSE_MS = 160;
const MAX_PAUSE_MS = 300;
const KEY_GRACE_MS = 50;
const searchable = (value: string) => value.length >= SEARCH_MIN_CHARS ? value : "";

interface UseSearchStateOptions {
  paged?: boolean;
  onSearchChange: (query: string) => void;
  /**
   * The transcript the field searches: the open session in the open tab.
   * When it changes (another session, another tab - even on the same
   * session) the field starts empty, as the store's find does (T8).
   */
  resetKey?: string;
}

interface UseSearchStateReturn {
  searchQuery: string;
  deferredSearchQuery: string;
  isSearchPending: boolean;
  handleSearchInput: (e: React.ChangeEvent<HTMLInputElement>) => void;
  handleClearSearch: () => void;
  setSearchQuery: (query: string) => void;
}

export const useSearchState = ({
  onSearchChange,
  resetKey,
  paged = false,
}: UseSearchStateOptions): UseSearchStateReturn => {
  const [searchQuery, setField] = useState("");
  const [submitted, setSubmitted] = useState("");
  const deferredSearchQuery = useDeferredValue(submitted);
  const isSearchPending = searchable(searchQuery) !== deferredSearchQuery;
  const lastKey = useRef(-Infinity);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const cancel = useCallback(() => {
    if (timer.current !== null) clearTimeout(timer.current);
    timer.current = null;
  }, []);

  const setSearchQuery = useCallback((value: string) => {
    cancel();
    setField(value);
    setSubmitted(searchable(value));
  }, [cancel]);

  const handleSearchInput = useCallback((e: React.ChangeEvent<HTMLInputElement>) => {
    const value = e.target.value;
    const now = performance.now();
    const interval = now - lastKey.current;
    lastKey.current = now;
    if (!paged || !searchable(value) || Math.abs(value.length - searchQuery.length) > 1) {
      setSearchQuery(value);
      return;
    }
    cancel();
    setField(value);
    // Allow the next key at the current typing pace. A longer break
    // starts a new phrase at the shortest delay.
    const pause = interval > MAX_PAUSE_MS
      ? MIN_PAUSE_MS
      : Math.min(MAX_PAUSE_MS, Math.max(MIN_PAUSE_MS, interval + KEY_GRACE_MS));
    timer.current = setTimeout(() => {
      timer.current = null;
      setSubmitted(value);
    }, pause);
  }, [cancel, paged, searchQuery, setSearchQuery]);

  const handleClearSearch = useCallback(() => {
    lastKey.current = -Infinity;
    setSearchQuery("");
  }, [setSearchQuery]);
  useLayoutEffect(() => {
    handleClearSearch();
    return cancel;
  }, [resetKey, handleClearSearch, cancel]);

  useEffect(() => {
    onSearchChange(deferredSearchQuery);
  }, [deferredSearchQuery, onSearchChange]);

  return {
    searchQuery,
    deferredSearchQuery,
    isSearchPending,
    handleSearchInput,
    handleClearSearch,
    setSearchQuery,
  };
};
