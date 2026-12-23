//! The same projection as linearSearchMessages in src/utils/searchIndex.ts.
//! Global search has different fields and limits. Here a space separates
//! parts, occurrences don't overlap and limits count JS UTF-16 code units.

use super::SessionSearchField;
use crate::models::ClaudeMessage;
use memchr::memmem::Finder;
use serde_json::Value;

const MAX_TEXT: usize = 10_000;
const MAX_INPUT: usize = 5_000;

#[derive(Default)]
pub(super) struct Text(Option<String>);

// Object.values visits canonical 32-bit array indices first (1, 2, 10),
// then the remaining properties in the order serialized over IPC.
fn array_index(key: &str) -> Option<u32> {
    if !key.as_bytes().first()?.is_ascii_digit() || (key.starts_with('0') && key.len() > 1) {
        return None;
    }
    key.parse::<u32>().ok().filter(|i| *i != u32::MAX)
}

impl Text {
    pub fn as_str(&self) -> &str {
        self.0.as_deref().unwrap_or_default()
    }

    pub fn bytes(&self) -> usize {
        self.0.as_ref().map_or(0, String::capacity)
    }

    pub fn append(&mut self, other: Self) {
        if let Some(part) = other.0 {
            if self.0.is_none() {
                self.0 = Some(part);
            } else {
                self.push(&part);
            }
        }
    }

    fn push(&mut self, part: &str) {
        if let Some(text) = self.0.as_mut() {
            text.push(' ');
            text.push_str(part);
        } else {
            self.0 = Some(part.to_owned());
        }
    }

    fn limited(&mut self, part: &str, budget: &mut usize) {
        if part.len() <= *budget {
            self.push(part);
            *budget -= if part.is_ascii() {
                part.len()
            } else {
                part.encode_utf16().count()
            };
            return;
        }
        let end = part.char_indices().find_map(|(offset, ch)| {
            if *budget < ch.len_utf16() {
                *budget = 0;
                Some(offset)
            } else {
                *budget -= ch.len_utf16();
                None
            }
        });
        self.push(&part[..end.unwrap_or(part.len())]);
    }

    fn fields(&mut self, value: &Value, keys: &[&str]) {
        for key in keys {
            if let Some(part) = value.get(*key).and_then(Value::as_str) {
                self.push(part);
            }
        }
    }

    fn input(&mut self, value: &Value, budget: &mut usize) {
        if *budget == 0 {
            return;
        }
        match value {
            Value::String(text) => self.limited(text, budget),
            Value::Number(_) | Value::Bool(_) => {
                // JSON numbers are JS Numbers after crossing IPC (1.0 -> "1").
                let scalar = match value.as_f64() {
                    Some(0.0) => "0".to_string(),
                    Some(n) if !(1e-6..1e21).contains(&n.abs()) => {
                        let s = format!("{n:e}");
                        if n.abs() >= 1e21 {
                            s.replace('e', "e+")
                        } else {
                            s
                        }
                    }
                    Some(n) => n.to_string(),
                    None => value.to_string(),
                };
                self.push(&scalar);
                *budget = budget.saturating_sub(scalar.len());
            }
            Value::Array(items) => {
                for v in items {
                    if *budget == 0 {
                        break;
                    }
                    self.input(v, budget);
                }
            }
            Value::Object(map) => {
                // Ordinary tool inputs have named keys. Keep them allocation-free.
                if map.len() > 1 && map.keys().any(|key| array_index(key).is_some()) {
                    let mut entries: Vec<_> = map.iter().collect();
                    entries.sort_by_key(|(key, _)| array_index(key).unwrap_or(u32::MAX));
                    for (_, v) in entries {
                        if *budget == 0 {
                            break;
                        }
                        self.input(v, budget);
                    }
                } else {
                    for v in map.values() {
                        if *budget == 0 {
                            break;
                        }
                        self.input(v, budget);
                    }
                }
            }
            Value::Null => {}
        }
    }

    fn block(&mut self, field: SessionSearchField, item: &Value) {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        if field == SessionSearchField::ToolId {
            match kind {
                "tool_use" => self.fields(item, &["id"]),
                "tool_result" => self.fields(item, &["tool_use_id"]),
                _ => {}
            }
            return;
        }
        if let Some(s) = item.as_str() {
            self.push(s);
            return;
        }
        if kind == "image" || !item.is_object() {
            return;
        }

        let content = &item["content"];
        // SDK serverToolTexts: only recorded plaintext is searchable.
        if kind == "text_editor_code_execution_tool_result" {
            if content["type"] == "text_editor_code_execution_str_replace_result" {
                if let Some(lines) = content["lines"].as_array() {
                    for line in lines.iter().filter_map(Value::as_str) {
                        self.push(line);
                    }
                }
            }
            self.fields(content, &["error_message"]);
        } else if kind == "tool_search_tool_result" {
            if content["type"] == "tool_search_tool_search_result" {
                if let Some(refs) = content["tool_references"].as_array() {
                    for tool in refs.iter().filter(|t| t["type"] == "tool_reference") {
                        self.fields(tool, &["tool_name"]);
                    }
                }
            }
            self.fields(content, &["error_message"]);
        }

        for key in ["text", "thinking"] {
            if let Some(s) = item[key].as_str() {
                self.limited(s, &mut { MAX_TEXT });
            }
        }

        match kind {
            "tool_use" | "server_tool_use" | "mcp_tool_use" => {
                if kind == "mcp_tool_use" {
                    self.fields(item, &["server_name", "tool_name"]);
                } else {
                    self.fields(item, &["name"]);
                }
                if item["input"].is_object() {
                    self.input(&item["input"], &mut { MAX_INPUT });
                }
            }
            "tool_result" => self.fields(item, &["content"]),
            "web_search_tool_result" => {
                if let Some(results) = content.as_array() {
                    for result in results {
                        self.fields(result, &["title", "url"]);
                    }
                } else {
                    self.fields(content, &["title", "url"]);
                }
            }
            "document" => {
                self.fields(item, &["title", "context"]);
                if item["source"]["type"] == "text" {
                    self.fields(&item["source"], &["data"]);
                }
            }
            "search_result" => {
                self.fields(item, &["title", "source"]);
                if let Some(parts) = content.as_array() {
                    for part in parts {
                        self.fields(part, &["text"]);
                    }
                }
            }
            "mcp_tool_result" => {
                self.fields(item, &["content"]);
                self.fields(content, &["text", "uri"]);
            }
            "web_fetch_tool_result" => {
                self.fields(content, &["url"]);
                self.fields(&content["content"], &["title"]);
            }
            "code_execution_tool_result" | "bash_code_execution_tool_result" => {
                self.fields(content, &["stdout", "stderr"]);
            }
            "text_editor_code_execution_tool_result" => self.fields(content, &["path", "content"]),
            "tool_search_tool_result" => {
                if let Some(results) = content.as_array() {
                    for result in results {
                        self.fields(result, &["tool_name", "server_name", "description"]);
                    }
                }
            }
            _ => {}
        }
    }

    fn lowercase(mut self) -> Self {
        if let Some(text) = self.0.as_mut() {
            if text.is_ascii() {
                text.make_ascii_lowercase();
            } else {
                *text = text.to_lowercase();
            }
        }
        self
    }

    pub fn result(field: SessionSearchField, block: &Value) -> Self {
        let mut out = Self::default();
        out.block(field, block);
        out.lowercase()
    }

    pub fn content(field: SessionSearchField, msg: &ClaudeMessage) -> Self {
        let mut out = Self::default();
        match &msg.content {
            Some(Value::String(s)) if field == SessionSearchField::Content && !s.is_empty() => {
                out.push(s);
            }
            Some(Value::Array(items)) => {
                for item in items {
                    out.block(field, item);
                }
            }
            _ => {}
        }
        out.lowercase()
    }

    // A merged result appears after the last content block, before the
    // top-level name/ID and the source message's own result metadata.
    pub fn suffix(field: SessionSearchField, msg: &ClaudeMessage) -> Self {
        let mut out = Self::default();
        if msg.message_type == "system" && field == SessionSearchField::Content {
            if let Some(meta) = &msg.compact_metadata {
                out.fields(meta, &["warning"]);
            }
        }
        if msg.message_type == "assistant" {
            if let Some(tool) = &msg.tool_use {
                let key = if field == SessionSearchField::ToolId {
                    "id"
                } else {
                    "name"
                };
                out.fields(tool, &[key]);
            }
        }
        if field == SessionSearchField::Content
            && matches!(msg.message_type.as_str(), "user" | "assistant")
        {
            if let Some(raw) = msg.tool_use_result.as_ref() {
                if let Some(s) = raw.as_str().filter(|s| !s.is_empty()) {
                    out.limited(s, &mut { MAX_INPUT });
                }
                for key in ["stdout", "stderr", "content"] {
                    if let Some(s) = raw[key].as_str() {
                        out.limited(s, &mut { MAX_INPUT });
                    }
                }
            }
        }
        out.lowercase()
    }

    /// Above the cache budget, count and discard finished text immediately.
    /// Keep only the unmatched tail that might cross a later block boundary.
    pub fn consume(&mut self, finder: &Finder<'_>, may_append: bool) -> usize {
        let Some(text) = self.0.take() else {
            return 0;
        };
        let query = finder.needle();
        if !may_append || !query.contains(&b' ') {
            return finder.find_iter(text.as_bytes()).count();
        }
        let mut count = 0;
        let mut end = 0;
        for pos in finder.find_iter(text.as_bytes()) {
            count += 1;
            end = pos + query.len();
        }
        let mut start = text.len().saturating_sub(query.len() - 1).max(end);
        while !text.is_char_boundary(start) {
            start += 1;
        }
        let tail = &text[start..];
        self.0 = Some(tail.to_owned());
        count
    }
}
