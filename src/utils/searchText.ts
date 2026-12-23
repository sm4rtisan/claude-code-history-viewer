import { serverToolTexts } from "./anthropicServerTools";
import type { ClaudeMessage } from "../types";
import type { SearchFilterType, SearchMatch } from "../store/slices/types";

// Provider-specific fields are narrowed at extraction time. This is also
// the only part of each message that crosses the worker boundary.
export interface SearchMessage extends Pick<ClaudeMessage, "uuid" | "type" | "content"> {
  toolUse?: unknown;
  toolUseResult?: unknown;
  compactMetadata?: unknown;
}

// Type guards for safe type checking
const isRecord = (value: unknown): value is Record<string, unknown> => {
  return typeof value === "object" && value !== null && !Array.isArray(value);
};

const hasStringProperty = (
  obj: Record<string, unknown>,
  key: string,
): boolean => {
  return key in obj && typeof obj[key] === "string";
};

// 검색 가능한 텍스트 추출 (content 검색용)
const MAX_TEXT_LENGTH = 10000; // 최대 10KB만 인덱싱 (텍스트용)
const MAX_INPUT_LENGTH = 5000; // tool_use.input 값 인덱싱 상한 (도구당)

// tool_use.input(객체)의 문자열/숫자 값을 재귀적으로 수집한다.
// 키가 아니라 값만 인덱싱해 글로벌(rust) 검색과 동작을 맞추고,
// budget으로 총 길이를 제한해 거대한 input이 인덱스를 부풀리지 않게 한다. (#429)
const collectInputValues = (
  value: unknown,
  parts: string[],
  budget: { remaining: number },
): void => {
  if (budget.remaining <= 0) return;
  if (typeof value === "string") {
    const s = value.slice(0, budget.remaining);
    parts.push(s);
    budget.remaining -= s.length;
  } else if (typeof value === "number" || typeof value === "boolean") {
    parts.push(String(value));
    budget.remaining -= String(value).length;
  } else if (Array.isArray(value)) {
    for (const v of value) {
      if (budget.remaining <= 0) break;
      collectInputValues(v, parts, budget);
    }
  } else if (isRecord(value)) {
    for (const v of Object.values(value)) {
      if (budget.remaining <= 0) break;
      collectInputValues(v, parts, budget);
    }
  }
};

const extractSearchableText = (message: SearchMessage): string => {
  const parts: string[] = [];

  try {
    // content 추출
    if (message.content) {
      if (typeof message.content === "string") {
        parts.push(message.content);
      } else if (Array.isArray(message.content)) {
        for (const item of message.content) {
          if (typeof item === "string") {
            parts.push(item);
          } else if (isRecord(item)) {
            const itemType = item.type as string | undefined;
            parts.push(...serverToolTexts(itemType, item.content));

            // Skip image content (base64 data is not searchable)
            if (itemType === "image") {
              continue;
            }

            // text content (길이 제한)
            if (hasStringProperty(item, "text")) {
              parts.push((item.text as string).slice(0, MAX_TEXT_LENGTH));
            }
            // thinking content (길이 제한)
            if (hasStringProperty(item, "thinking")) {
              parts.push((item.thinking as string).slice(0, MAX_TEXT_LENGTH));
            }
            // tool_use: name + input values (file_path, command, query 등) (#429)
            if (itemType === "tool_use") {
              if (hasStringProperty(item, "name"))
                parts.push(item.name as string);
              if (isRecord(item.input))
                collectInputValues(item.input, parts, {
                  remaining: MAX_INPUT_LENGTH,
                });
            }
            // tool_result: content
            if (
              itemType === "tool_result" &&
              hasStringProperty(item, "content")
            ) {
              parts.push(item.content as string);
            }
            // server_tool_use: name + input values (#429)
            if (itemType === "server_tool_use") {
              if (hasStringProperty(item, "name"))
                parts.push(item.name as string);
              if (isRecord(item.input))
                collectInputValues(item.input, parts, {
                  remaining: MAX_INPUT_LENGTH,
                });
            }
            // web_search_tool_result: titles and urls
            if (
              itemType === "web_search_tool_result" &&
              isRecord(item.content)
            ) {
              extractWebSearchResults(item.content, parts);
            } else if (
              itemType === "web_search_tool_result" &&
              Array.isArray(item.content)
            ) {
              for (const result of item.content) {
                if (isRecord(result)) {
                  if (hasStringProperty(result, "title"))
                    parts.push(result.title as string);
                  if (hasStringProperty(result, "url"))
                    parts.push(result.url as string);
                }
              }
            }
            // document: title, context
            if (itemType === "document") {
              if (hasStringProperty(item, "title"))
                parts.push(item.title as string);
              if (hasStringProperty(item, "context"))
                parts.push(item.context as string);
              // Also extract text content from PlainTextSource
              if (
                isRecord(item.source) &&
                (item.source as Record<string, unknown>).type === "text"
              ) {
                const source = item.source as Record<string, unknown>;
                if (hasStringProperty(source, "data"))
                  parts.push(source.data as string);
              }
            }
            // search_result: title, source, content texts
            if (itemType === "search_result") {
              if (hasStringProperty(item, "title"))
                parts.push(item.title as string);
              if (hasStringProperty(item, "source"))
                parts.push(item.source as string);
              if (Array.isArray(item.content)) {
                for (const textContent of item.content) {
                  if (
                    isRecord(textContent) &&
                    hasStringProperty(textContent, "text")
                  ) {
                    parts.push(textContent.text as string);
                  }
                }
              }
            }
            // mcp_tool_use: server_name, tool_name + input values (#429)
            if (itemType === "mcp_tool_use") {
              if (hasStringProperty(item, "server_name"))
                parts.push(item.server_name as string);
              if (hasStringProperty(item, "tool_name"))
                parts.push(item.tool_name as string);
              if (isRecord(item.input))
                collectInputValues(item.input, parts, {
                  remaining: MAX_INPUT_LENGTH,
                });
            }
            // mcp_tool_result: text content
            if (itemType === "mcp_tool_result") {
              extractMCPToolResultText(item.content, parts);
            }
            // web_fetch_tool_result: url, title
            if (
              itemType === "web_fetch_tool_result" &&
              isRecord(item.content)
            ) {
              const content = item.content as Record<string, unknown>;
              if (hasStringProperty(content, "url"))
                parts.push(content.url as string);
              if (isRecord(content.content)) {
                const doc = content.content as Record<string, unknown>;
                if (hasStringProperty(doc, "title"))
                  parts.push(doc.title as string);
              }
            }
            // code_execution_tool_result: stdout, stderr
            if (
              itemType === "code_execution_tool_result" &&
              isRecord(item.content)
            ) {
              const content = item.content as Record<string, unknown>;
              if (hasStringProperty(content, "stdout"))
                parts.push(content.stdout as string);
              if (hasStringProperty(content, "stderr"))
                parts.push(content.stderr as string);
            }
            // bash_code_execution_tool_result: stdout, stderr
            if (
              itemType === "bash_code_execution_tool_result" &&
              isRecord(item.content)
            ) {
              const content = item.content as Record<string, unknown>;
              if (hasStringProperty(content, "stdout"))
                parts.push(content.stdout as string);
              if (hasStringProperty(content, "stderr"))
                parts.push(content.stderr as string);
            }
            // text_editor_code_execution_tool_result: path, content
            if (
              itemType === "text_editor_code_execution_tool_result" &&
              isRecord(item.content)
            ) {
              const content = item.content as Record<string, unknown>;
              if (hasStringProperty(content, "path"))
                parts.push(content.path as string);
              if (hasStringProperty(content, "content"))
                parts.push(content.content as string);
            }
            // tool_search_tool_result: tool names, descriptions
            if (
              itemType === "tool_search_tool_result" &&
              Array.isArray(item.content)
            ) {
              for (const result of item.content) {
                if (isRecord(result)) {
                  if (hasStringProperty(result, "tool_name"))
                    parts.push(result.tool_name as string);
                  if (hasStringProperty(result, "server_name"))
                    parts.push(result.server_name as string);
                  if (hasStringProperty(result, "description"))
                    parts.push(result.description as string);
                }
              }
            }
          }
        }
      }
    }

    const compactMetadata: unknown =
      message.type === "system" ? message.compactMetadata : undefined;
    if (
      isRecord(compactMetadata) &&
      hasStringProperty(compactMetadata, "warning")
    ) {
      parts.push(compactMetadata.warning as string);
    }

    // toolUse name 추출
    if (
      message.type === "assistant" &&
      isRecord(message.toolUse) &&
      hasStringProperty(message.toolUse, "name")
    ) {
      parts.push(message.toolUse.name as string);
    }

    // toolUseResult 추출 (큰 내용은 처음 부분만 인덱싱)
    const MAX_CONTENT_LENGTH = 5000; // 최대 5KB만 인덱싱
    if (
      (message.type === "user" || message.type === "assistant") &&
      message.toolUseResult
    ) {
      const result = message.toolUseResult;
      if (typeof result === "string") {
        parts.push(result.slice(0, MAX_CONTENT_LENGTH));
      } else if (isRecord(result)) {
        if (hasStringProperty(result, "stdout")) {
          parts.push((result.stdout as string).slice(0, MAX_CONTENT_LENGTH));
        }
        if (hasStringProperty(result, "stderr")) {
          parts.push((result.stderr as string).slice(0, MAX_CONTENT_LENGTH));
        }
        if (hasStringProperty(result, "content")) {
          parts.push((result.content as string).slice(0, MAX_CONTENT_LENGTH));
        }
      }
    }
  } catch (error) {
    console.error("[SearchIndex] Error extracting searchable text:", error);
  }

  return parts.join(" ");
};

// Helper: Extract text from web search results
const extractWebSearchResults = (
  content: Record<string, unknown>,
  parts: string[],
): void => {
  if (hasStringProperty(content, "title")) parts.push(content.title as string);
  if (hasStringProperty(content, "url")) parts.push(content.url as string);
};

// Helper: Extract text from MCP tool result
const extractMCPToolResultText = (content: unknown, parts: string[]): void => {
  if (typeof content === "string") {
    parts.push(content);
  } else if (isRecord(content)) {
    if (hasStringProperty(content, "text")) {
      parts.push(content.text as string);
    }
    if (hasStringProperty(content, "uri")) {
      parts.push(content.uri as string);
    }
  }
};

// Tool ID 추출 (tool_use_id, tool_use.id 검색용)
const extractToolIds = (message: SearchMessage): string => {
  const ids: string[] = [];

  try {
    // message.content 배열에서 tool_use와 tool_result의 id 추출
    if (Array.isArray(message.content)) {
      for (const item of message.content) {
        if (isRecord(item)) {
          // tool_use의 id
          if (item.type === "tool_use" && hasStringProperty(item, "id")) {
            ids.push(item.id as string);
          }
          // tool_result의 tool_use_id
          if (
            item.type === "tool_result" &&
            hasStringProperty(item, "tool_use_id")
          ) {
            ids.push(item.tool_use_id as string);
          }
        }
      }
    }

    // toolUse 객체의 id
    if (
      message.type === "assistant" &&
      isRecord(message.toolUse) &&
      hasStringProperty(message.toolUse, "id")
    ) {
      ids.push(message.toolUse.id as string);
    }
  } catch (error) {
    console.error("[SearchIndex] Error extracting tool IDs:", error);
  }

  return ids.join(" ");
};

// The transcript uses case-insensitive substrings, including punctuation and
// fragments inside a word. Token or prefix filters would drop valid rows.
function find<T extends { uuid: string }>(
  rows: readonly T[],
  query: string,
  textOf: (row: T) => string,
): SearchMatch[] {
  if (!query.trim()) return [];
  const needle = query.toLowerCase();
  const hits: SearchMatch[] = [];
  for (let i = rows.length - 1; i >= 0; i--) {
    const row = rows[i];
    if (!row) continue;
    const text = textOf(row);
    let matchCount = 0;
    let pos = 0;
    while ((pos = text.indexOf(needle, pos)) !== -1) {
      matchCount++;
      pos += needle.length;
    }
    if (matchCount) {
      hits.push({ messageUuid: row.uuid, messageIndex: i, matchIndex: matchCount - 1, matchCount });
    }
  }
  return hits;
}

/** One page needs neither a second copy of the conversation nor a worker. */
export function scanMessages(
  messages: SearchMessage[],
  query: string,
  field: SearchFilterType,
): SearchMatch[] {
  const extract = field === "toolId" ? extractToolIds : extractSearchableText;
  return find(messages, query, (message) => extract(message).toLowerCase());
}

interface IndexedMessage {
  uuid: string;
  content: string;
  toolId: string;
}

/** Keep just the two searchable projections for one fully loaded conversation.
 * The worker can release the input messages after building these rows. */
export class MessageSearchIndex {
  private rows: IndexedMessage[] | null = null;

  build(messages: SearchMessage[]) {
    this.rows = messages.map((message) => ({
      uuid: message.uuid,
      content: extractSearchableText(message).toLowerCase(),
      toolId: extractToolIds(message).toLowerCase(),
    }));
  }

  search(query: string, field: SearchFilterType = "content") {
    return find(this.rows ?? [], query, (row) => row[field]);
  }

  isReady() {
    return this.rows !== null;
  }

  clear() {
    this.rows = null;
  }
}
