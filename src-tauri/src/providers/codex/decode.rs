//! One rollout state machine for full exports, analytics and random-access
//! windows. Only the latter keep the small per-record replay instructions.

use super::{
    convert_codex_compacted, convert_codex_event, convert_codex_item_with_tool, evidence,
    extract_last_token_usage, extract_token_totals, session_id_from_rollout_filename,
};
use crate::models::tool_results::{append_content_block, ToolOwners};
use crate::models::{ClaudeMessage, TokenUsage};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone, Default)]
struct Context {
    session: String,
    model: Option<String>,
    turn: evidence::TurnState,
}

/// Everything needed to render one line without reading its predecessors.
/// The turn may hold a large environment snapshot. Share it until it changes.
#[derive(Default)]
pub(super) struct Recipe {
    context: Arc<Context>,
    counter: u64,
    tool: Option<Box<str>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Projection {
    Index,
    Search,
    Stats,
    Full,
}

impl Recipe {
    fn project(
        &self,
        row: &Value,
        counter: &mut u64,
        projection: Projection,
    ) -> Option<ClaudeMessage> {
        let payload = row.get("payload")?;
        let timestamp = row.get("timestamp").and_then(Value::as_str).unwrap_or("");
        let session = &self.context.session;
        let mut msg = match row.get("type")?.as_str()? {
            "response_item" => {
                let mut msg = convert_codex_item_with_tool(
                    payload,
                    self.tool.as_deref(),
                    session,
                    self.context.model.as_ref(),
                    timestamp,
                    counter,
                    projection,
                )?;
                if projection == Projection::Full {
                    evidence::content_items(&mut msg, payload);
                }
                msg
            }
            "event_msg" => convert_codex_event(payload, session, timestamp, counter)?,
            // Compaction markers have no source turn in the original projection.
            "compacted" => {
                return Some(convert_codex_compacted(
                    payload, session, timestamp, counter,
                ))
            }
            _ => return None,
        };
        if projection == Projection::Full {
            self.context.turn.attach(&mut msg);
        }
        Some(msg)
    }

    /// Display content only. Search does not examine turn attachments or
    /// producer-specific evidence. Both remain in the final full decode.
    pub(super) fn search_content(&self, row: &Value) -> Option<Value> {
        self.project(row, &mut 0, Projection::Search)?.content
    }

    pub(super) fn replay(&self, row: &Value) -> Option<ClaudeMessage> {
        let mut counter = self.counter;
        self.project(row, &mut counter, Projection::Full)
    }

    pub(super) fn weight(&self, previous: Option<&Self>) -> usize {
        let own = self.tool.as_deref().map_or(0, str::len);
        if previous.is_some_and(|r| Arc::ptr_eq(&self.context, &r.context)) {
            return own;
        }
        own + size_of::<Context>()
            + self.context.session.capacity()
            + self.context.model.as_ref().map_or(0, String::capacity)
            + self.context.turn.heap_bytes()
    }
}

#[derive(Clone, Copy)]
pub(super) struct Source<'a> {
    pub slot: usize,
    pub start: usize,
    pub bytes: &'a [u8],
}

pub(super) trait Sink {
    const PROJECTION: Projection;
    fn push(&mut self, src: Source<'_>, recipe: Recipe, message: ClaudeMessage);
    fn file_change(&mut self, src: Source<'_>, row: Value);
    fn usage(&mut self, usage: TokenUsage);
    fn session_meta(&mut self, _payload: &Value, _first: bool) {}
    fn turn_context(&mut self, _payload: &Value) {}
}

#[derive(Default)]
pub(super) struct Collector<const STATS_ONLY: bool> {
    pub messages: Vec<ClaudeMessage>,
    pub cwd: Option<String>,
    has_meta_cwd: bool,
    // Only relevant to forks whose first header had no working directory.
    pub replayed_cwd: Option<String>,
    pending_changes: Vec<Value>,
    tools: ToolOwners,
}

/// Each Codex call is a single assistant tool block. The global counters
/// inspect both that block and the explicit `tool_use`, including the names
/// passed to Skill and Agent. Do not keep patches, shell scripts or prompts.
fn retain_stats_fields(message: &mut ClaudeMessage) {
    let Some(tool) = message.tool_use.as_mut() else {
        message.content = None;
        return;
    };
    let field = match tool.get("name").and_then(Value::as_str) {
        Some("Skill") => Some("skill"),
        Some("Agent") => Some("subagent_type"),
        _ => None,
    };
    if let Some(input) = tool.get_mut("input") {
        match (field, input.as_object_mut()) {
            (Some(key), Some(object)) => {
                object.retain(|name, value| name == key && value.is_string());
            }
            _ => *input = Value::Null,
        }
    }
    message.content = Some(Value::Array(vec![tool.clone()]));
}

impl<const STATS_ONLY: bool> Sink for Collector<STATS_ONLY> {
    const PROJECTION: Projection = if STATS_ONLY {
        Projection::Stats
    } else {
        Projection::Full
    };

    // The sidebar assigns the first header's cwd, falling back to the last
    // turn_context. Its separate prefix filter uses the first *populated*
    // header. Retain that distinction for damaged forks without a second
    // open or decompression (including files with no session_meta at all).
    fn session_meta(&mut self, payload: &Value, first: bool) {
        if !STATS_ONLY || self.has_meta_cwd || self.replayed_cwd.is_some() {
            return;
        }
        if let Some(cwd) = payload.get("cwd").and_then(Value::as_str) {
            if first {
                self.cwd = Some(cwd.to_owned());
                self.has_meta_cwd = true;
            } else {
                self.replayed_cwd = Some(cwd.to_owned());
            }
        }
    }

    fn turn_context(&mut self, payload: &Value) {
        if STATS_ONLY && !self.has_meta_cwd {
            if let Some(cwd) = payload.get("cwd").and_then(Value::as_str) {
                self.cwd = Some(cwd.to_owned());
            }
        }
    }

    fn push(&mut self, _: Source<'_>, _: Recipe, mut message: ClaudeMessage) {
        if self.tools.move_results(&mut message, |i, block| {
            if !STATS_ONLY {
                append_content_block(&mut self.messages[i], block);
            }
        }) {
            return;
        }
        if STATS_ONLY {
            retain_stats_fields(&mut message);
        }
        self.tools.remember(&message, self.messages.len());
        for record in self.pending_changes.drain(..) {
            evidence::file_change(&mut message, record);
        }
        self.messages.push(message);
    }

    fn file_change(&mut self, src: Source<'_>, row: Value) {
        if STATS_ONLY {
            return;
        }
        let record = serde_json::json!({"sourceLine":src.slot,"record":row});
        if let Some(carrier) = self.messages.last_mut() {
            evidence::file_change(carrier, record);
        } else {
            self.pending_changes.push(record);
        }
    }

    fn usage(&mut self, usage: TokenUsage) {
        if let Some(last) = self.messages.last_mut() {
            if last.message_type == "assistant" && last.usage.is_none() {
                last.usage = Some(usage);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Decoder {
    context: Arc<Context>,
    meta_seen: bool,
    counter: u64,
    totals: (u32, u32, u32),
    pending_tools: HashMap<String, Box<str>>,
    scratch: Vec<u8>,
}

impl Decoder {
    pub fn new(path: &Path) -> Self {
        Self {
            context: Arc::new(Context {
                session: session_id_from_rollout_filename(path).unwrap_or_default(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    pub fn accept<S: Sink>(&mut self, src: Source<'_>, out: &mut S) {
        self.scratch.clear();
        self.scratch.extend_from_slice(src.bytes);
        let Ok(row) = simd_json::from_slice::<Value>(&mut self.scratch) else {
            return;
        };
        let kind = row.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "session_meta" {
            // Replayed history in a fork cannot replace the first session ID.
            let first = !self.meta_seen;
            self.meta_seen = true;
            if let Some(payload) = row.get("payload") {
                out.session_meta(payload, first);
                if first {
                    Arc::make_mut(&mut self.context).session = payload
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .into();
                }
            }
            return;
        }
        let Some(payload) = row.get("payload") else {
            return;
        };
        let event = payload.get("type").and_then(Value::as_str).unwrap_or("");
        let mut tool = None;
        let mut finish = false;
        match kind {
            "turn_context" => {
                if S::PROJECTION == Projection::Search {
                    return;
                }
                out.turn_context(payload);
                let ctx = Arc::make_mut(&mut self.context);
                if S::PROJECTION != Projection::Stats {
                    ctx.turn.context(payload);
                }
                if let Some(model) = payload.get("model").and_then(Value::as_str) {
                    ctx.model = Some(model.to_string());
                }
                return;
            }
            "response_item" => {
                if let Some(id) = payload.get("call_id").and_then(Value::as_str) {
                    if matches!(event, "function_call" | "custom_tool_call") {
                        let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
                        self.pending_tools.insert(id.into(), name.into());
                    } else if matches!(event, "function_call_output" | "custom_tool_call_output") {
                        // A tool name authenticates just one producer header.
                        tool = self.pending_tools.remove(id);
                    }
                }
            }
            "event_msg" => {
                if evidence::is_file_change(payload) {
                    out.file_change(src, row);
                    return;
                }
                match event {
                    "task_started" | "turn_started"
                        if matches!(S::PROJECTION, Projection::Full | Projection::Index) =>
                    {
                        Arc::make_mut(&mut self.context).turn.start(payload);
                    }
                    "task_complete" | "turn_complete" | "turn_aborted" => finish = true,
                    "token_count" if S::PROJECTION == Projection::Search => return,
                    "token_count" => {
                        if let Some(usage) = self.usage(payload) {
                            out.usage(usage);
                        }
                        return;
                    }
                    "user_message" | "agent_message" => return,
                    _ => {}
                }
            }
            "compacted" => {}
            _ => return,
        }

        let recipe = Recipe {
            context: self.context.clone(),
            counter: self.counter,
            tool,
        };
        if let Some(msg) = recipe.project(&row, &mut self.counter, S::PROJECTION) {
            out.push(src, recipe, msg);
        }
        if finish {
            Arc::make_mut(&mut self.context).turn.finish();
        }
    }

    fn usage(&mut self, payload: &Value) -> Option<TokenUsage> {
        let totals = extract_token_totals(payload).or_else(|| extract_last_token_usage(payload))?;
        let (input, output, cached) = if self.totals.0 == 0 && self.totals.1 == 0 {
            totals
        } else {
            (
                totals.0.saturating_sub(self.totals.0),
                totals.1.saturating_sub(self.totals.1),
                totals.2.saturating_sub(self.totals.2),
            )
        };
        self.totals = totals;
        let service_tier = payload
            .get("service_tier")
            .or_else(|| payload.get("serviceTier"))
            .or_else(|| payload.get("usage")?.get("service_tier"))
            .and_then(Value::as_str)
            .map(str::to_string);
        Some(TokenUsage {
            input_tokens: Some(input.saturating_sub(cached)),
            output_tokens: Some(output),
            cache_read_input_tokens: Some(cached),
            service_tier,
            ..Default::default()
        })
    }
}

/// Search consumes content before joining tool blocks across rows, and needs
/// no token deltas, file evidence, turn attachments or complete Vec of rows.
pub(crate) fn visit_search_messages(
    path: &Path,
    file: &std::fs::File,
    limit: Option<u64>,
    visit: impl FnMut(ClaudeMessage),
) -> Result<(), String> {
    struct Search<F>(F);
    impl<F: FnMut(ClaudeMessage)> Sink for Search<F> {
        const PROJECTION: Projection = Projection::Search;
        fn push(&mut self, _: Source<'_>, _: Recipe, message: ClaudeMessage) {
            (self.0)(message);
        }
        fn file_change(&mut self, _: Source<'_>, _: Value) {}
        fn usage(&mut self, _: TokenUsage) {}
    }
    let mut decoder = Decoder::new(path);
    let mut sink = Search(visit);
    super::visit_open_lines(path, file, limit, |bytes| {
        if !bytes.is_empty() {
            decoder.accept(
                Source {
                    slot: 0,
                    start: 0,
                    bytes,
                },
                &mut sink,
            );
        }
        true
    })
}
