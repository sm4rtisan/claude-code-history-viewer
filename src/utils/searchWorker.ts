import type { SearchFilterType } from "../store/slices/types";
import { MessageSearchIndex, type SearchMessage } from "./searchText";

type Request =
  | { type: "build"; messages: SearchMessage[] }
  | { type: "search"; id: number; query: string; filterType: SearchFilterType }
  | { type: "clear" };

const index = new MessageSearchIndex();

self.onmessage = ({ data }: MessageEvent<Request>) => {
  switch (data.type) {
    case "build":
      index.build(data.messages);
      self.postMessage({ type: "build-complete", count: data.messages.length });
      break;
    case "search":
      self.postMessage({
        type: "search-result",
        id: data.id,
        results: index.search(data.query, data.filterType),
      });
      break;
    case "clear":
      index.clear();
      break;
  }
};
