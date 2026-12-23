//! Pair each result with the nearest earlier assistant tool call. Row numbers
//! refer to the retained messages, including a mixed user row when only some
//! of its blocks were moved. A later call may reuse an ID.

use super::ClaudeMessage;
use serde_json::Value;
use std::collections::HashMap;

pub(crate) fn is_tool_result(block: &Value) -> bool {
    block.get("type").and_then(Value::as_str) == Some("tool_result")
}

#[derive(Default)]
pub(crate) struct ToolOwners(HashMap<String, usize>);

impl ToolOwners {
    /// Returns whether this message can receive a later result.
    pub fn remember(&mut self, message: &ClaudeMessage, row: usize) -> bool {
        if message.message_type != "assistant" {
            return false;
        }
        let mut found = false;
        if let Some(blocks) = message.content.as_ref().and_then(Value::as_array) {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                    if let Some(id) = block.get("id").and_then(Value::as_str) {
                        self.0.insert(id.to_owned(), row);
                        found = true;
                    }
                }
            }
        }
        found
    }

    /// Move the matched blocks. Return true only when the input row itself
    /// disappears. Empty arrays, orphans and unrelated blocks stay visible.
    pub fn move_results(
        &self,
        message: &mut ClaudeMessage,
        mut append: impl FnMut(usize, Value),
    ) -> bool {
        if message.message_type != "user" || self.0.is_empty() {
            return false;
        }
        let Some(blocks) = message.content.as_mut().and_then(Value::as_array_mut) else {
            return false;
        };
        if blocks.is_empty() {
            return false;
        }
        blocks.retain_mut(|block| {
            if is_tool_result(block) {
                if let Some(row) = block
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .and_then(|id| self.0.get(id))
                {
                    append(*row, block.take());
                    return false;
                }
            }
            true
        });
        blocks.is_empty()
    }
}

pub(crate) fn append_content_block(message: &mut ClaudeMessage, block: Value) {
    match &mut message.content {
        Some(Value::Array(blocks)) => blocks.push(block),
        _ => message.content = Some(Value::Array(vec![block])),
    }
}
