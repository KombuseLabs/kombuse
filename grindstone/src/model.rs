//! Permissive serde models for the transcript JSONL format.
//!
//! The format evolves with every CLI release, so every field is optional and
//! unknown fields are ignored here. Which entry types and fields an adapter
//! knows is its `FormatSpec`'s business; what it does not know is reported,
//! never fatal (spec §2 / design rule 4).

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::Value;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawEntry {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub uuid: Option<String>,
    // NB: no sessionId field — sessions are keyed by file stem, and some
    // entries carry BOTH `sessionId` and `session_id`, which a serde alias
    // would reject as a duplicate field.
    pub timestamp: Option<String>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub version: Option<String>,
    pub entrypoint: Option<String>,
    #[serde(default)]
    pub is_sidechain: bool,
    #[serde(default)]
    pub is_meta: bool,
    // user
    pub prompt_id: Option<String>,
    pub tool_denial_kind: Option<String>,
    // assistant
    pub request_id: Option<String>,
    pub effort: Option<String>,
    // user + assistant
    pub message: Option<Value>,
    // user entries carrying a tool result: the CLI's own record of it
    // (`persistedOutputPath` when it moved a large output to a file)
    pub tool_use_result: Option<Value>,
    // queue-operation
    pub operation: Option<String>,
    // file-history-delta
    pub tracking_path: Option<String>,
    // file-history-snapshot
    pub snapshot: Option<Value>,
    // subagent transcripts
    pub agent_id: Option<String>,
    // cost-state: Claude Code's own running totals since the process started
    // (`startTime`), kept as JSON values so an unexpected number type can not
    // make the whole line unreadable
    pub start_time: Option<Value>,
    #[serde(rename = "totalCostUSD")]
    pub total_cost_usd: Option<Value>,
    #[serde(rename = "totalAPIDuration")]
    pub total_api_duration: Option<Value>,
    #[serde(rename = "totalAPIDurationWithoutRetries")]
    pub total_api_duration_without_retries: Option<Value>,
    pub total_tool_duration: Option<Value>,
    pub total_duration: Option<Value>,
    pub total_lines_added: Option<Value>,
    pub total_lines_removed: Option<Value>,
    pub has_unknown_model_cost: Option<Value>,
}

/// `<session>/subagents/**/agent-<id>.meta.json`, written by the CLI next to
/// a subagent transcript. Only the fields grindstone uses; all optional.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentMeta {
    pub agent_type: Option<String>,
    pub description: Option<String>,
    /// The `tool_use` block that spawned the agent (absent for workflow agents).
    pub tool_use_id: Option<String>,
    pub parent_agent_id: Option<String>,
    pub spawn_depth: Option<Value>,
    pub finished: Option<bool>,
}

impl RawEntry {
    pub fn ts_ms(&self) -> Option<i64> {
        self.timestamp.as_deref().and_then(crate::util::parse_ts_ms)
    }
}

/// Extracted view of a `user` entry's `message.content`.
pub struct UserContent<'a> {
    /// Concatenated text of the string form or all `text` blocks: what the
    /// cycle metrics measure.
    pub text: String,
    /// Each non-empty text on its own: the string form (no block index) or
    /// a `text` block with its index in `content`.
    pub texts: Vec<(Option<usize>, &'a str)>,
    pub tool_results: Vec<ToolResultBlock<'a>>,
}

pub struct ToolResultBlock<'a> {
    /// Index of the block in `message.content`.
    pub block: usize,
    pub tool_use_id: &'a str,
    pub is_error: bool,
    /// Serialized JSON length of the `content` field (content-safe size proxy).
    pub content_bytes: i64,
    pub content_text: String,
    /// Whether the content holds an `image` block.
    pub has_image: bool,
}

pub fn extract_user_content(message: Option<&Value>) -> UserContent<'_> {
    let mut out = UserContent {
        text: String::new(),
        texts: Vec::new(),
        tool_results: Vec::new(),
    };
    let Some(content) = message.and_then(|m| m.get("content")) else {
        return out;
    };
    match content {
        Value::String(s) => {
            out.text = s.clone();
            if !s.is_empty() {
                out.texts.push((None, s));
            }
        }
        Value::Array(blocks) => {
            for (i, b) in blocks.iter().enumerate() {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            if !out.text.is_empty() {
                                out.text.push('\n');
                            }
                            out.text.push_str(t);
                            if !t.is_empty() {
                                out.texts.push((Some(i), t));
                            }
                        }
                    }
                    Some("tool_result") => {
                        let Some(id) = b.get("tool_use_id").and_then(Value::as_str) else {
                            continue;
                        };
                        let content = b.get("content");
                        let content_text = match content {
                            Some(Value::String(s)) => s.clone(),
                            Some(v @ Value::Array(_)) => collect_text_blocks(v),
                            _ => String::new(),
                        };
                        out.tool_results.push(ToolResultBlock {
                            block: i,
                            tool_use_id: id,
                            is_error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                            content_bytes: content
                                .map(|c| serde_json::to_string(c).map(|s| s.len()).unwrap_or(0))
                                .unwrap_or(0) as i64,
                            content_text,
                            has_image: content.and_then(Value::as_array).is_some_and(|blocks| {
                                blocks
                                    .iter()
                                    .any(|b| b.get("type").and_then(Value::as_str) == Some("image"))
                            }),
                        });
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    out
}

fn collect_text_blocks(v: &Value) -> String {
    let mut s = String::new();
    let mut seen_text = false;
    if let Value::Array(items) = v {
        for it in items {
            if it.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(t) = it.get("text").and_then(Value::as_str) {
                    if seen_text {
                        s.push('\n');
                    }
                    seen_text = true;
                    s.push_str(t);
                }
            }
        }
    }
    s
}

/// Extracted view of an `assistant` entry's `message`.
pub struct AssistantMessage<'a> {
    /// `message.id`, the response id every streamed entry repeats.
    pub id: Option<&'a str>,
    pub model: Option<&'a str>,
    pub stop_reason: Option<&'a str>,
    pub usage: Option<&'a Value>,
    pub tool_uses: Vec<ToolUseBlock<'a>>,
    pub n_text_blocks: i32,
    /// `(kind, block index, text)` for `include_text`: every thinking block,
    /// and every `text` block that is not empty (kind `assistant_text`).
    pub texts: Vec<(&'static str, usize, String)>,
}

pub struct ToolUseBlock<'a> {
    /// Index of the block in `message.content`.
    pub block: usize,
    pub id: &'a str,
    pub name: &'a str,
    pub input: Option<&'a Value>,
}

pub fn extract_assistant_message(message: Option<&Value>, want_text: bool) -> AssistantMessage<'_> {
    let mut out = AssistantMessage {
        id: None,
        model: None,
        stop_reason: None,
        usage: None,
        tool_uses: Vec::new(),
        n_text_blocks: 0,
        texts: Vec::new(),
    };
    let Some(m) = message else { return out };
    out.id = m.get("id").and_then(Value::as_str);
    out.model = m.get("model").and_then(Value::as_str);
    out.stop_reason = m.get("stop_reason").and_then(Value::as_str);
    out.usage = m.get("usage");
    if let Some(Value::Array(blocks)) = m.get("content") {
        for (i, b) in blocks.iter().enumerate() {
            match b.get("type").and_then(Value::as_str) {
                Some("tool_use") => {
                    if let Some(id) = b.get("id").and_then(Value::as_str) {
                        out.tool_uses.push(ToolUseBlock {
                            block: i,
                            id,
                            name: b.get("name").and_then(Value::as_str).unwrap_or(""),
                            input: b.get("input"),
                        });
                    }
                }
                Some("text") => {
                    out.n_text_blocks += 1;
                    if want_text {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                out.texts.push(("assistant_text", i, t.to_string()));
                            }
                        }
                    }
                }
                Some("thinking") if want_text => {
                    if let Some(t) = b.get("thinking").and_then(Value::as_str) {
                        out.texts.push(("thinking", i, t.to_string()));
                    }
                }
                _ => {}
            }
        }
    }
    out
}

pub fn usage_i64(usage: Option<&Value>, key: &str) -> i64 {
    usage
        .and_then(|u| u.get(key))
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

pub fn usage_nested_i64(usage: Option<&Value>, outer: &str, key: &str) -> i64 {
    usage
        .and_then(|u| u.get(outer))
        .and_then(|o| o.get(key))
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

pub fn usage_str<'a>(usage: Option<&'a Value>, key: &str) -> Option<&'a str> {
    usage.and_then(|u| u.get(key)).and_then(Value::as_str)
}

/// The role a `user` or `assistant` entry's message has: `message.role`,
/// else the entry type.
pub fn message_role<'a>(message: Option<&'a Value>, entry_type: &'a str) -> &'a str {
    message
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        .unwrap_or(entry_type)
}

/// The JSON text of field `key` of the JSON object `object`, exactly as
/// written (the last one if the key repeats, as for a parsed `Value`).
pub fn raw_field<'a>(object: &'a str, key: &str) -> Option<&'a str> {
    let fields: HashMap<String, &'a RawValue> = serde_json::from_str(object).ok()?;
    fields.get(key).map(|v| v.get())
}

/// The JSON text of each element of the JSON array `array`, as written.
pub fn raw_elements(array: &str) -> Option<Vec<&str>> {
    let items: Vec<&RawValue> = serde_json::from_str(array).ok()?;
    Some(items.into_iter().map(RawValue::get).collect())
}

/// A tool input as text: a string as the string itself, any other value as
/// its JSON text as `raw` finds it in the line (serialized anew if it can
/// not), nothing for null or an absent value.
pub fn input_text<'a>(
    value: Option<&Value>,
    raw: impl FnOnce() -> Option<&'a str>,
) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        v => Some(raw().map(String::from).unwrap_or_else(|| v.to_string())),
    }
}

/// The JSON text of each block of a transcript line's `message.content`, as
/// written; None unless the line holds such an array.
pub fn raw_message_content(line: &[u8]) -> Option<Vec<&str>> {
    let line = std::str::from_utf8(line).ok()?;
    raw_elements(raw_field(raw_field(line, "message")?, "content")?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_json_keeps_the_text_as_written() {
        let line = r#"{"message": {"content": [{"type":"text","text":"a"}, {"type":"tool_use", "input": {"b" : 1, "a":"ü"}}]}, "x": 1}"#;
        let blocks = raw_message_content(line.as_bytes()).unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(raw_field(blocks[1], "input"), Some(r#"{"b" : 1, "a":"ü"}"#));
        assert_eq!(raw_field(blocks[0], "input"), None);
        // a repeated key: the last one, as a parsed Value has it
        assert_eq!(raw_field(r#"{"k":1,"k":[2]}"#, "k"), Some("[2]"));
        assert!(raw_message_content(br#"{"message":{"content":"a string"}}"#).is_none());
    }

    #[test]
    fn inputs_are_strings_or_json_text() {
        let raw = || Some(r#"{"b" : 1}"#);
        assert_eq!(
            input_text(Some(&Value::String("ls".into())), raw),
            Some("ls".into())
        );
        let object: Value = serde_json::from_str(r#"{"b":1}"#).unwrap();
        assert_eq!(input_text(Some(&object), raw), Some(r#"{"b" : 1}"#.into()));
        assert_eq!(
            input_text(Some(&object), || None),
            Some(r#"{"b":1}"#.into())
        );
        assert_eq!(input_text(Some(&Value::Null), raw), None);
        assert_eq!(input_text(None, raw), None);
    }
}
