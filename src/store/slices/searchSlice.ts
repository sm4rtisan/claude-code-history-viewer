/**
 * Search Slice
 *
 * Handles global search and session search (KakaoTalk-style navigation).
 */

import { api } from "@/services/api";
import { toast } from "sonner";
import type { ClaudeMessage, SearchFilters } from "../../types";
import i18n from "../../i18n";
import { errorDetail } from "@/utils/errorDetail";
import type { StateCreator } from "zustand";
import { hasUnloadedMessages } from "@/utils/pagination";
import { hiddenBranchUuids } from "@/utils/conversationBranches";
import {
  groupedMatches,
  occurrenceAt,
  occurrenceCount,
  retainedOccurrenceIndex,
  type SessionSearchHit,
} from "@/utils/sessionMatches";
import { ownPlace, ownWork } from "@/navigation/ownership";
import { searchLoadedMessages } from "../../utils/searchIndex";
import { MESSAGE_PAGE_SIZE } from "./messageSlice";
import {
  type SearchState,
  type SearchFilterType,
  type FullAppStore,
  createEmptySearchState,
} from "./types";
import { getWslSearchableProviderIds, hasNonDefaultProvider } from "../../utils/providers";

// ============================================================================
// State Interface
// ============================================================================

export interface SearchSliceState {
  // Global search
  searchQuery: string;
  searchResults: ClaudeMessage[];
  searchFilters: SearchFilters;
  // Session search
  sessionSearch: SearchState;
}

export interface SearchSliceActions {
  // Global search
  searchMessages: (query: string, filters?: SearchFilters) => Promise<void>;
  setSearchFilters: (filters: SearchFilters) => void;
  // Session search
  setSessionSearchQuery: FullAppStore["setSessionSearchQuery"];
  setSearchFilterType: (filterType: SearchFilterType) => void;
  goToNextMatch: () => void;
  goToPrevMatch: () => void;
  goToMatchIndex: (index: number) => void;
  clearSessionSearch: () => void;
}

export type SearchSlice = SearchSliceState & SearchSliceActions;

// ============================================================================
// Initial State
// ============================================================================

const initialSearchState: SearchSliceState = {
  searchQuery: "",
  searchResults: [],
  searchFilters: {},
  sessionSearch: {
    query: "",
    matches: [],
    currentMatchIndex: -1,
    isSearching: false,
    filterType: "content" as SearchFilterType,
    results: [],
  },
};

// ============================================================================
// Slice Creator
// ============================================================================

export const createSearchSlice: StateCreator<
  FullAppStore,
  [],
  [],
  SearchSlice
> = (set, get) => {
  // Monotonic request token for setSessionSearchQuery: protects against
  // stale async results overwriting newer ones when the user types quickly
  // and the Worker is still building (linear fallback is sync, Worker path
  // is async - earlier async result can otherwise land on top of a later
  // sync result).
  let sessionSearchRequestId = 0;
  let globalSearchRequestId = 0;
  let pendingFind: { path: string; response: Promise<SessionSearchHit[]> } | null = null;

  return {
  ...initialSearchState,

  // Global search
  searchMessages: async (query: string, filters: SearchFilters = {}) => {
    const { claudePath, activeProviders } = get();
    const hasNonClaudeProviders = hasNonDefaultProvider(activeProviders);
    const customClaudePaths = get().userMetadata?.settings?.customClaudePaths;
    const hasCustomPaths = customClaudePaths != null && customClaudePaths.length > 0;
    const settings = get().userMetadata?.settings;
    const wslEnabled = settings?.wsl?.enabled ?? false;
    const hasAlternativeSource = hasNonClaudeProviders || hasCustomPaths || wslEnabled;
    const nativeClaudePath = claudePath || undefined;
    const wslProviders = wslEnabled ? getWslSearchableProviderIds(activeProviders) : undefined;

    // Not scoped to a project: the latest call owns the results - a clear
    // included, so a search still pending when the query is cleared lands
    // nothing. Its failure is feedback, raised only while no navigation has
    // begun since.
    const requestId = ++globalSearchRequestId;

    if (!query.trim() || (!claudePath && !hasAlternativeSource)) {
      set({ searchResults: [], searchQuery: "" });
      return;
    }

    set({ searchQuery: query });
    const owner = ownWork(get, {
      isLatest: () => requestId === globalSearchRequestId,
    });
    try {
      const results = (hasNonClaudeProviders || hasCustomPaths || wslEnabled)
        ? await api<ClaudeMessage[]>("search_all_providers", {
            claudePath: nativeClaudePath,
            query,
            activeProviders,
            filters,
            customClaudePaths: hasCustomPaths ? customClaudePaths : undefined,
            wslEnabled,
            wslProviders,
            wslExcludedDistros: settings?.wsl?.excludedDistros ?? [],
          })
        : await api<ClaudeMessage[]>("search_messages", {
            claudePath: nativeClaudePath,
            query,
            filters,
          });
      if (owner.ownsData()) set({ searchResults: results });
    } catch (error) {
      console.error("Failed to search messages:", error);
      if (!owner.ownsFeedback()) return;
      // A search that failed says so; the app and its tabs stay.
      toast.error(i18n.t("error.searchFailed", { detail: errorDetail(error) }));
    }
  },

  setSearchFilters: (filters: SearchFilters) => {
    set({ searchFilters: filters });
  },

  // Session search (KakaoTalk-style navigation)
  setSessionSearchQuery: async (query, source) => {
    const requestId = ++sessionSearchRequestId;
    const { sessionSearch } = get();
    const { filterType } = sessionSearch;
    const { selectedSession, activeDocumentId, excludeSidechain, showSystemMessages } = get();
    const sessionPath = selectedSession?.file_path;
    const provider = selectedSession?.provider ?? "claude";
    // Its toast is feedback: also gone once the user has navigated.
    const ownsPlace = ownPlace(get);

    // Empty query clears search results
    if (!query.trim()) {
      set((state) => ({
        sessionSearch: createEmptySearchState(state.sessionSearch.filterType),
      }));
      return;
    }

    // A pending user search still owns navigation if a newer page lands
    // first. A completed one needs fresh counts and highlights only.
    const passive = source === "watcher" && !sessionSearch.isSearching;
    if (!passive) {
      set({ sessionSearch: { ...sessionSearch, query, isSearching: true } });
    }

    const publish = (hits: SessionSearchHit[], messages?: ClaudeMessage[]) => {
      const matches = groupedMatches(hits);
      const current = get().sessionSearch;
      const active = passive ? occurrenceAt(current.matches, current.currentMatchIndex) : undefined;
      set({
        sessionSearch: {
          query,
          matches,
          currentMatchIndex: retainedOccurrenceIndex(matches, active),
          // A navigation command may have arrived during the scan.
          preserveScroll: passive && current === sessionSearch,
          isSearching: false,
          filterType,
          results: messages
            ? matches.map((m) => messages[m.messageIndex]).filter((m): m is ClaudeMessage => !!m)
            : [],
        },
      });
    };

    // Helper: predicate "this request is still the latest one AND the user
    // is still on the session it was issued for". Re-checked after EVERY
    // await and in the catch path — a session switch does not bump the
    // request id, so the id alone cannot stop a stale result (or a stale
    // error) from landing on the new session's state.
    const isStillLatest = () =>
      requestId === sessionSearchRequestId &&
      get().selectedSession?.file_path === sessionPath &&
      (get().selectedSession?.provider ?? "claude") === provider &&
      get().activeDocumentId === activeDocumentId &&
      get().excludeSidechain === excludeSidechain &&
      get().showSystemMessages === showSystemMessages &&
      get().sessionSearch.query === query &&
      get().sessionSearch.filterType === filterType;

    try {
      // A partial window needs the whole conversation's search positions.
      // Keep the paged messages intact, even after jumping to the oldest hit.
      const state = get();
      if (sessionPath && hasUnloadedMessages(state.pagination)) {
        // While a large file is being scanned, only send the newest edit
        // once it finishes. A different session is free to start immediately.
        if (pendingFind?.path === sessionPath) {
          await pendingFind.response.catch(() => undefined);
          if (!isStillLatest()) return;
        }
        const response = api<SessionSearchHit[]>("search_session_messages", {
          provider,
          sessionPath,
          query,
          filterType,
          excludeSidechain: excludeSidechain && state.parentSessionStack.length === 0,
          showSystemMessages,
          hiddenUuids: hiddenBranchUuids(state.conversationBranches, state.branchSelections),
        });
        pendingFind = { path: sessionPath, response };
        const hits = await response.finally(() => {
          if (pendingFind?.response === response) pendingFind = null;
        });
        if (!isStillLatest()) return;
        publish(hits);
        return;
      }

      // A complete session needs no more I/O. Keep the same grouping and
      // occurrence order when scrolling has just loaded its last page.
      const messages = await state.fetchFullSessionMessages();
      if (!isStillLatest()) return;
      const hits = await searchLoadedMessages(messages, query, filterType, MESSAGE_PAGE_SIZE);
      if (!isStillLatest() || get().messages !== state.messages) return;
      publish(hits, messages);
    } catch (error) {
      console.error("[Search] Failed to search messages:", error);
      // Drop stale error: a newer search has already started and owns
      // the `isSearching` state.
      if (!isStillLatest()) return;
      const message = error instanceof Error ? error.message : String(error);
      if (ownsPlace()) toast.error(`Failed to search messages: ${message}`);
      set((state) => ({
        sessionSearch: {
          query,
          matches: [],
          currentMatchIndex: -1,
          isSearching: false,
          filterType: state.sessionSearch.filterType,
          results: [],
        },
      }));
    } finally {
      // The spinner is this search's to stop, also when the session changed
      // under it (nothing else would) - unless a newer search took it over.
      if (
        requestId === sessionSearchRequestId &&
        get().sessionSearch.isSearching
      ) {
        set((state) => ({
          sessionSearch: { ...state.sessionSearch, isSearching: false },
        }));
      }
    }
  },

  goToNextMatch: () => {
    const { sessionSearch } = get();
    const totalMatches = occurrenceCount(sessionSearch.matches);
    if (totalMatches === 0) return;

    const nextIndex = (sessionSearch.currentMatchIndex + 1) % totalMatches;
    set({
      sessionSearch: {
        ...sessionSearch,
        preserveScroll: false,
        currentMatchIndex: nextIndex,
      },
    });
  },

  goToPrevMatch: () => {
    const { sessionSearch } = get();
    if (sessionSearch.matches.length === 0) return;

    const totalMatches = occurrenceCount(sessionSearch.matches);
    const prevIndex =
      sessionSearch.currentMatchIndex <= 0
        ? totalMatches - 1
        : sessionSearch.currentMatchIndex - 1;

    set({
      sessionSearch: {
        ...sessionSearch,
        preserveScroll: false,
        currentMatchIndex: prevIndex,
      },
    });
  },

  goToMatchIndex: (index: number) => {
    const { sessionSearch } = get();
    const total = occurrenceCount(sessionSearch.matches);

    if (!Number.isInteger(index) || index < 0 || index >= total) {
      console.warn(
        `[Search] Invalid match index: ${index} (total: ${total})`
      );
      return;
    }

    set({
      sessionSearch: {
        ...sessionSearch,
        preserveScroll: false,
        currentMatchIndex: index,
      },
    });
  },

  // A clear is the latest request too: a search still running lands nothing.
  clearSessionSearch: () => {
    sessionSearchRequestId += 1;
    set((state) => ({
      sessionSearch: createEmptySearchState(state.sessionSearch.filterType),
    }));
  },

  setSearchFilterType: (filterType: SearchFilterType) => {
    sessionSearchRequestId += 1;
    set(() => ({
      sessionSearch: createEmptySearchState(filterType),
    }));
  },
  };
};
