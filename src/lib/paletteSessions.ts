import type { ClaudeMessage, ClaudeProject, ClaudeSession } from "@/types";
import { loadSessionsFor } from "./preloadSession";

type Sessions = Map<string, ClaudeSession>;
type Lookup = Promise<ClaudeSession | undefined>;

// A preview and its click use the same result object. Let go of the file path
// with that search answer, even when the project remains in the sidebar.
const cache = new WeakMap<ClaudeProject, {
  excludeSidechain: boolean;
  lookups: WeakMap<ClaudeMessage, Lookup>;
}>();

export async function paletteSessions(
  project: ClaudeProject,
  excludeSidechain: boolean,
  results: ClaudeMessage[],
): Promise<Sessions> {
  let current = cache.get(project);
  if (current?.excludeSidechain !== excludeSidechain) {
    current = { excludeSidechain, lookups: new WeakMap() };
    cache.set(project, current);
  }
  const { lookups } = current;
  const byId = new Map<string, Lookup>();
  for (const result of results) {
    const pending = lookups.get(result);
    if (pending) byId.set(result.sessionId, pending);
  }
  const ids = new Set(results.map((result) => result.sessionId));
  const missing = [...ids].filter((id) => !byId.has(id));
  if (missing.length) {
    const batch = loadSessionsFor(project, excludeSidechain, missing).then((sessions) => {
      // Preserve the first match in provider order, just like the sidebar.
      const matches: Sessions = new Map();
      for (const session of sessions) {
        for (const id of [session.session_id, session.actual_session_id]) {
          if (id && !matches.has(id)) matches.set(id, session);
        }
      }
      return matches;
    });
    for (const id of missing) byId.set(id, batch.then((rows) => rows.get(id)));
  }

  const matches: Sessions = new Map();
  await Promise.all(results.map(async (result) => {
    const pending = byId.get(result.sessionId)!;
    lookups.set(result, pending);
    try {
      const session = await pending;
      if (session) matches.set(result.sessionId, session);
    } finally {
      // A miss or a failed preview must not prevent a later click retry.
      if (!matches.has(result.sessionId) && lookups.get(result) === pending) lookups.delete(result);
    }
  }));
  return matches;
}
