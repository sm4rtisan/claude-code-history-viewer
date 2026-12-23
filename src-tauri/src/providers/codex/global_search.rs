//! Global text search. Codex ranks through the end of every rollout.
//! Open Interpreter shares the rejection pass and caps in discovery order.
//! In-session navigation uses the separate message index.
use super::{
    decode, extract_session_cwd, get_existing_session_dirs, is_discoverable_rollout, load_messages,
    project_identity, visit_rollout_lines,
};
use crate::commands::session::SearchFilters;
use crate::models::ClaudeMessage;
use crate::utils::{
    par_map_bounded, search_json_value_case_insensitive, search_result_priority,
    ASCII_LOWERCASE_SOURCES,
};
use chrono::DateTime;
use memchr::{memchr2_iter, memchr_iter, memmem};
use rayon::prelude::*;
use serde_json::Value;
use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

fn bytes_contain_query_case_insensitive(haystack: &[u8], query: &[u8]) -> bool {
    if query.is_empty() {
        return true;
    }
    if haystack.len() < query.len() {
        return false;
    }

    let first_lower = query[0].to_ascii_lowercase();
    let first_upper = query[0].to_ascii_uppercase();
    let matches_at = |start: usize| {
        haystack
            .get(start..start + query.len())
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(query))
    };

    if first_lower == first_upper {
        memchr_iter(first_lower, haystack).any(matches_at)
    } else {
        memchr2_iter(first_lower, first_upper, haystack).any(matches_at)
    }
}

pub(in crate::providers) const SEARCH_BATCH: usize = 8;

/// A cheap rejection pass shared by the two rollout readers. Decoding a
/// candidate still uses each provider's full role, filter and result rules.
pub(in crate::providers) struct RolloutQuery<'a> {
    lower: &'a str,
    markers: Vec<memmem::Finder<'static>>,
    literal: Option<memmem::Finder<'a>>,
    counter: bool,
}

impl<'a> RolloutQuery<'a> {
    pub(in crate::providers) fn new(lower: &'a str) -> Self {
        // Generated labels and joined arrays may not occur verbatim in the
        // input. A quoted tag (never a substring like reasoning_output_tokens)
        // only requests an exact check of that record, not a whole-file load.
        let joined = lower.contains(' ');
        let tool = "tool_use".contains(lower);
        let counter = "codex-".contains(lower)
            || "codex-".ends_with(lower.trim_end_matches(|c: char| c.is_ascii_digit()));
        let shell = tool || joined || "bash".contains(lower);
        let generated = [
            ("compacted", "conversation compacted".contains(lower)),
            ("context_compacted", "context compacted".contains(lower)),
            (
                "turn_aborted",
                joined
                    || lower.contains(',')
                    || "text".contains(lower)
                    || "[turn aborted] reason: unknown, turn: ".contains(lower),
            ),
            ("local_shell_call", shell),
            ("function_call", shell || "unknown".contains(lower)),
            (
                "custom_tool_call",
                counter || tool || "custom_tool".contains(lower),
            ),
            (
                "web_search_call",
                counter || tool || "websearch".contains(lower),
            ),
            ("function_call_output", "tool_result".contains(lower)),
            ("custom_tool_call_output", "tool_result".contains(lower)),
            (
                "refusal",
                joined || "text".contains(lower) || "[refusal] refused".contains(lower),
            ),
            (
                "reasoning",
                lower.contains('\n') || "thinking".contains(lower),
            ),
            ("agent_reasoning", "thinking".contains(lower)),
        ];
        let mut markers: Vec<_> = generated
            .into_iter()
            .filter(|(_, needed)| *needed)
            .map(|(tag, _)| memmem::Finder::new(&format!("\"{tag}\"")).into_owned())
            .collect();
        // Unicode lowercasing can also produce ASCII from non-ASCII input.
        for (letter, source) in ASCII_LOWERCASE_SOURCES {
            if lower.contains(letter) {
                markers.push(memmem::Finder::new(source));
            }
        }
        // An unbroken uncased word must already occur in the raw record
        // (or in escaped JSON). Generated labels are ASCII, and argument
        // and reasoning joins insert separators. Numeric fallback IDs are
        // the exception; those still require the record-type checks.
        let literal = lower
            .split(|c: char| {
                crate::utils::can_be_lowercase_output(c)
                    || c.is_whitespace()
                    || c.is_ascii_punctuation()
            })
            .max_by_key(|word| word.len())
            .filter(|word| !counter && word.len() >= 3)
            .map(memmem::Finder::new);

        Self {
            lower,
            markers,
            literal,
            counter,
        }
    }

    fn candidate(&self, line: &[u8]) -> bool {
        if let Some(literal) = &self.literal {
            if literal.find(line).is_none() {
                return line.contains(&b'\\');
            }
            if literal.needle().len() == self.lower.len() {
                return true;
            }
        }
        let raw = if self.lower.is_ascii() {
            bytes_contain_query_case_insensitive(line, self.lower.as_bytes())
        } else {
            String::from_utf8_lossy(line)
                .to_lowercase()
                .contains(self.lower)
        };
        raw || line.contains(&b'\\') || self.markers.iter().any(|tag| tag.find(line).is_some())
    }

    pub(in crate::providers) fn may_match(&self, path: &Path) -> bool {
        let mut found = false;
        let mut buf = Vec::new();
        let projection = decode::Recipe::default();
        let scanned = visit_rollout_lines(path, |line| {
            if !self.candidate(line) {
                return true;
            }

            buf.clear();
            buf.extend_from_slice(line);
            let Ok(row) = simd_json::from_slice::<Value>(&mut buf) else {
                return true;
            };
            // Fallback tool IDs can contain the per-file counter. A
            // line-local projection cannot know its value.
            if self.counter
                && row.get("payload").is_some_and(|p| {
                    matches!(
                        p.get("type").and_then(Value::as_str),
                        Some("custom_tool_call" | "web_search_call")
                    ) && p.get("call_id").and_then(Value::as_str).is_none()
                        && p.get("id").and_then(Value::as_str).is_none()
                })
            {
                found = true;
                return false;
            }
            found = projection
                .search_content(&row)
                .is_some_and(|content| rollout_content_matches(&content, self.lower));
            !found
        });
        scanned.is_ok() && found
    }
}

/// Search the historical display shape, excluding only the additive evidence fields.
/// Used by both providers sharing the Codex rollout parser; returned messages
/// still retain the full evidence envelope.
pub(in crate::providers) fn rollout_content_matches(content: &Value, query_lower: &str) -> bool {
    let Some(blocks) = content.as_array() else {
        return search_json_value_case_insensitive(content, query_lower);
    };
    blocks.iter().any(|block| {
        if block.get("type").and_then(Value::as_str) == Some("tool_result") {
            block.as_object().is_some_and(|fields| {
                fields.iter().any(|(key, value)| {
                    !matches!(
                        key.as_str(),
                        "toolUseResult" | "toolUseResultSource" | "codexOutput" | "codexEvidence"
                    ) && search_json_value_case_insensitive(value, query_lower)
                })
            })
        } else {
            search_json_value_case_insensitive(block, query_lower)
        }
    })
}

fn is_searchable_codex_result(message: &ClaudeMessage) -> bool {
    !matches!(message.role.as_deref(), Some("developer" | "system"))
}

// Parse the timestamp once per hit. A busy history can merge thousands of
// files into the same four buckets, comparing the retained hits each time.
struct RankedHit {
    message: ClaudeMessage,
    time: Option<DateTime<chrono::FixedOffset>>,
    priority: usize,
}

impl RankedHit {
    fn newest_first(a: &Self, b: &Self) -> Ordering {
        match (a.time, b.time) {
            (None, None) => b.message.timestamp.cmp(&a.message.timestamp),
            _ => b.time.cmp(&a.time),
        }
    }
}

fn search_rollout(path: &Path, query: &str, filters: &SearchFilters<'_>) -> Vec<RankedHit> {
    let Ok(messages) = load_messages(&path.to_string_lossy()) else {
        return Vec::new();
    };
    let mut hits = Vec::new();
    let mut identity = None;
    for mut msg in messages {
        if !is_searchable_codex_result(&msg)
            || !filters.matches_message(&msg)
            || !msg
                .content
                .as_ref()
                .is_some_and(|content| rollout_content_matches(content, query))
        {
            continue;
        }
        let (name, project) = identity
            .get_or_insert_with(|| project_identity(extract_session_cwd(path).ok().flatten()));
        // A file may have been replaced since the project prefilter.
        if !filters.matches_project(Some(project), Some(name)) {
            return Vec::new();
        }
        msg.project_name = Some(name.clone());
        msg.project_path = Some(project.clone());
        hits.push(RankedHit {
            time: DateTime::parse_from_rfc3339(&msg.timestamp).ok(),
            priority: search_result_priority(&msg, query),
            message: msg,
        });
    }
    hits
}

/// Search Codex sessions for a query string.
///
/// Filters are applied before the result cap, and displayable conversation
/// text is kept ahead of tool-only matches so verbose tool transcripts cannot
/// crowd the user's prompt or the assistant's reply out of global search.
pub fn search(query: &str, limit: usize, filters: &Value) -> Result<Vec<ClaudeMessage>, String> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let session_dirs = get_existing_session_dirs()?;
    let query_lower = query.to_lowercase();
    let mut ranked_results: [Vec<RankedHit>; 4] = std::array::from_fn(|_| Vec::new());
    let rollout_paths: Vec<PathBuf> = session_dirs
        .into_iter()
        .flat_map(|session_dir| {
            WalkDir::new(session_dir)
                .min_depth(1)
                .into_iter()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_type().is_file())
                .filter(|entry| is_discoverable_rollout(entry.path()))
                .map(walkdir::DirEntry::into_path)
        })
        .collect();

    let filters = SearchFilters::parse(filters);
    let scoped = filters.has_project_filter();
    let probe = RolloutQuery::new(&query_lower);
    let candidate_paths: Vec<_> = par_map_bounded(rollout_paths, |path| {
        if scoped {
            let (name, project) = project_identity(extract_session_cwd(&path).ok().flatten());
            if !filters.matches_project(Some(&project), Some(&name)) {
                return None;
            }
        }
        probe.may_match(&path).then_some(path)
    })
    .into_iter()
    .flatten()
    .collect();

    // Limit how many decoded files coexist.
    // A parallel collect over the whole history held every matching transcript
    // until the slowest reader finished. Merge in discovery order to preserve
    // the ordering of equal timestamps at the result boundary.
    let mut batch = Vec::new();
    for paths in candidate_paths.chunks(SEARCH_BATCH) {
        paths
            .par_iter()
            .map(|path| search_rollout(path, &query_lower, &filters))
            .collect_into_vec(&mut batch);
        for file in batch.drain(..) {
            for hit in file {
                ranked_results[hit.priority].push(hit);
            }
            for bucket in &mut ranked_results {
                if bucket.len() > limit {
                    bucket.sort_unstable_by(RankedHit::newest_first);
                    bucket.truncate(limit);
                }
            }
        }
    }

    let mut results = Vec::new();
    for mut bucket in ranked_results {
        bucket.sort_unstable_by(RankedHit::newest_first);
        bucket.truncate(limit.saturating_sub(results.len()));
        results.extend(bucket.into_iter().map(|hit| hit.message));
        if results.len() == limit {
            break;
        }
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn search_prefilter_skips_unrelated_commands_but_checks_escaped_literals() {
        let source = br#"{"type":"response_item","payload":{"type":"function_call","arguments":{"cmd":["echo","alpha"]}}}"#;
        for query in ["echo 1234", "echo 문서", "echo クラウド"] {
            let probe = RolloutQuery::new(query);
            assert!(!probe.candidate(source), "{query}");
            assert!(probe.candidate(br#"{"text":"echo \u1234"}"#));
        }
        assert!(RolloutQuery::new("echo alpha").candidate(source));
        assert!(RolloutQuery::new("echo 문서").candidate("echo 문서".as_bytes()));
    }

    #[test]
    fn search_prefilter_matches_ascii_case_insensitively() {
        assert!(bytes_contain_query_case_insensitive(
            br#"{"text":"Windows Wallpaper Engine"}"#,
            b"wallpaper"
        ));
        assert!(bytes_contain_query_case_insensitive(
            br#"{"text":"WALLPAPER"}"#,
            b"wallpaper"
        ));
        assert!(!bytes_contain_query_case_insensitive(
            br#"{"text":"window manager"}"#,
            b"wallpaper"
        ));
    }

    #[test]
    fn search_prefilter_matches_json_escaped_text() {
        let tmp = TempDir::new().expect("temp dir should be created");
        let rollout_path = tmp.path().join("rollout-escaped.jsonl");
        fs::write(
            &rollout_path,
            concat!(
                r#"{"timestamp":"2026-08-13T08:00:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"\u0077allpaper"}]}}"#,
                "\n"
            ),
        )
        .expect("rollout should be written");

        assert!(RolloutQuery::new("wallpaper").may_match(&rollout_path));
    }
}
