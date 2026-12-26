use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

use crate::error::{BridgeError, Result};
use crate::usage::token_count;

const MAX_EVENT_BYTES: usize = 1024 * 1024;
const MAX_AGGREGATE_BYTES: usize = 32 * 1024 * 1024;
const MAX_PENDING_TOOL_BYTES: usize = 4 * 1024 * 1024;
const MAX_CHOICES: u64 = 128;
const MAX_TOOL_CALLS: u64 = 128;

fn invalid(message: &'static str) -> BridgeError {
    BridgeError::Upstream {
        status: 502,
        message: message.to_owned(),
    }
}

/// Decode only complete lines. HTTP chunks may split a UTF-8 code point, CRLF, or JSON field.
#[derive(Debug, Default)]
struct Events {
    line: Vec<u8>,
    data: String,
    previous_cr: bool,
    error_event: bool,
}

impl Events {
    fn push(&mut self, bytes: &[u8], report: &mut Report) -> Result<()> {
        for part in bytes.split_inclusive(|&b| matches!(b, b'\r' | b'\n')) {
            if report.done {
                break;
            }
            if self.previous_cr && part == b"\n" {
                self.previous_cr = false;
                continue;
            }
            self.previous_cr = part.ends_with(b"\r");
            let terminated = self.previous_cr || part.ends_with(b"\n");
            let text = &part[..part.len() - usize::from(terminated)];
            if self.data.len() + self.line.len() + text.len() > MAX_EVENT_BYTES {
                return Err(invalid("upstream SSE event exceeds 1 MiB"));
            }
            self.line.extend_from_slice(text);
            if terminated {
                self.end_line(report)?;
            }
        }
        Ok(())
    }

    fn end_line(&mut self, report: &mut Report) -> Result<()> {
        let line = std::str::from_utf8(&self.line)
            .map_err(|_| invalid("invalid UTF-8 in upstream SSE"))?
            .trim_start_matches('\u{feff}');
        if line.is_empty() {
            self.dispatch(report)?;
        } else if let Some(data) = line.strip_prefix("data:") {
            if !self.data.is_empty() {
                self.data.push('\n');
            }
            self.data.push_str(data.strip_prefix(' ').unwrap_or(data));
        } else if let Some(event) = line.strip_prefix("event:") {
            self.error_event = event.trim() == "error";
        } else if line.trim_start().starts_with('{') && self.data.is_empty() {
            // Some upstream responses contain a bare JSON object, including error envelopes.
            report.frame(line)?;
        }
        // Comments, retry hints, event IDs and unknown SSE fields carry no chat data.
        self.line.clear();
        Ok(())
    }

    fn dispatch(&mut self, report: &mut Report) -> Result<()> {
        report.explicit_error |= self.error_event;
        let data = self.data.trim();
        if !data.is_empty() {
            report.frame(data)?;
        }
        if self.error_event {
            return Err(invalid("upstream reported an SSE error event"));
        }
        self.data.clear();
        Ok(())
    }
}

#[derive(Debug, Default)]
struct Progress {
    finished: bool,
    saw_message: bool,
    pending: BTreeMap<u64, ToolCall>,
}

/// Passthrough retains bounded event scratch space and unfinished function arguments for
/// validation, plus terminal states and the most recent usage report.
/// Aggregation additionally collects the message deltas in `reply`.
#[derive(Debug, Default)]
struct Report {
    choices: BTreeMap<u64, Progress>,
    usage: Option<Value>,
    usage_updated: bool,
    explicit_error: bool,
    pending_tool_bytes: usize,
    done: bool,
    reply: Option<Reply>,
}

impl Report {
    fn frame(&mut self, data: &str) -> Result<()> {
        if data == "[DONE]" {
            self.ensure_complete()?;
            self.done = true;
            return Ok(());
        }
        let mut frame: Value = serde_json::from_str(data)
            .map_err(|_| invalid("invalid JSON in upstream SSE event"))?;
        if let Some(reply) = &mut self.reply {
            reply.metadata(&frame);
        }
        let has_usage = frame["usage"].is_object();
        // A trailing empty or partial report cannot erase a measured count. Keep
        // this decision at the event boundary so it never depends on HTTP chunking.
        if has_usage
            && (token_count(&frame["usage"]).is_some()
                || self.usage.as_ref().and_then(token_count).is_none())
        {
            self.usage = Some(frame["usage"].take());
            self.usage_updated = true;
        }
        if !frame["error"].is_null() {
            self.explicit_error = true;
            return Err(invalid("upstream reported a chat error"));
        }
        if has_usage && frame.get("choices").is_none() {
            return Ok(());
        }
        let choices = frame["choices"]
            .as_array()
            .ok_or_else(|| invalid("missing choices in upstream SSE event"))?;
        let mut seen = [false; MAX_CHOICES as usize];
        for choice in choices {
            if choices.len() > 1 && choice.get("index").is_none() {
                return Err(invalid("ambiguous choice indices in upstream SSE"));
            }
            let index = index_for(choice, 0, MAX_CHOICES)?;
            if std::mem::replace(&mut seen[index as usize], true) {
                return Err(invalid("duplicate choice index in upstream SSE event"));
            }
            let state = self.choices.entry(index).or_default();
            if state.finished {
                return Err(invalid("upstream sent data for an already finished choice"));
            }

            let reason = string_field(choice, "finish_reason")?.filter(|s| !s.trim().is_empty());
            let delta = choice
                .get("delta")
                .filter(|v| !v.is_null())
                .or_else(|| choice.get("message"));
            if let Some(delta) = delta {
                if !delta.is_object() {
                    return Err(invalid("invalid message delta in upstream SSE"));
                }
                // An explicitly empty string is valid. A role-only prologue followed by
                // an isolated finish marker does not establish that an answer arrived.
                for key in ["content", "reasoning_content", "reasoning", "refusal"] {
                    state.saw_message |= string_field(delta, key)?.is_some();
                }
                if !delta["tool_calls"].is_null() {
                    let calls = delta["tool_calls"]
                        .as_array()
                        .ok_or_else(|| invalid("invalid tool calls in upstream SSE"))?;
                    for (position, call) in calls.iter().enumerate() {
                        let i = index_for(call, position as u64, MAX_TOOL_CALLS)?;
                        let tool = state.pending.entry(i).or_default();
                        let previous = tool.size();
                        tool.append(call)?;
                        self.pending_tool_bytes += tool.size() - previous;
                        if self.pending_tool_bytes > MAX_PENDING_TOOL_BYTES {
                            return Err(invalid("unfinished upstream tool calls exceed 4 MiB"));
                        }
                    }
                }
            } else if reason.is_none() {
                return Err(invalid("missing message delta in upstream SSE"));
            }
            if let Some(reason) = reason {
                if reason == "tool_calls" && state.pending.is_empty() {
                    return Err(invalid("upstream finished without the promised tool calls"));
                }
                if !state.saw_message
                    && state.pending.is_empty()
                    && (reason != "content_filter" || delta.is_none())
                {
                    return Err(invalid("upstream finished without a message"));
                }
                if !state.pending.is_empty() && reason == "length" {
                    return Err(invalid("upstream truncated a tool call at the token limit"));
                }
                for call in state.pending.values() {
                    call.validate()?;
                }
                for call in state.pending.values() {
                    self.pending_tool_bytes -= call.size();
                }
                state.finished = true;
            }
            if let Some(reply) = &mut self.reply {
                let acc = reply.choices.entry(index).or_default();
                if let Some(delta) = delta {
                    acc.append(delta)?;
                }
                if let Some(reason) = reason {
                    acc.finish_reason = reason.to_owned();
                    acc.calls = std::mem::take(&mut state.pending);
                }
            }
            if state.finished {
                state.pending.clear();
            }
        }
        Ok(())
    }

    fn ensure_complete(&self) -> Result<()> {
        if self.choices.is_empty() || self.choices.values().any(|c| !c.finished) {
            return Err(invalid(
                "upstream SSE ended without a finished response for every choice",
            ));
        }
        Ok(())
    }
}

fn index_for(item: &Value, fallback: u64, limit: u64) -> Result<u64> {
    let index = match item.get("index") {
        None => Some(fallback),
        Some(value) => value.as_u64(),
    };
    index
        .filter(|i| *i < limit)
        .ok_or_else(|| invalid("invalid choice or tool index in upstream SSE"))
}

fn string_field<'a>(value: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match &value[key] {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s)),
        _ => Err(invalid("expected a string field in upstream SSE")),
    }
}

/// Observe forwarded events without keeping chat text. Pending tool arguments are released
/// as soon as their choice finishes.
/// On a parsing error the caller should discard this observer and record the failed response once.
#[derive(Debug, Default)]
pub struct SseObserver {
    events: Events,
    report: Report,
}

impl SseObserver {
    pub fn push_bytes(&mut self, chunk: &[u8]) -> Result<()> {
        self.events.push(chunk, &mut self.report)
    }

    /// A terminal SSE event allows the caller to stop reading even on a persistent connection.
    pub fn is_done(&self) -> bool {
        self.report.done
    }

    pub fn usage(&self) -> Option<&Value> {
        self.report.usage.as_ref()
    }

    /// True only for a server-declared error, not for malformed or truncated output.
    pub fn has_explicit_error(&self) -> bool {
        self.report.explicit_error
    }

    /// Finalize at EOF while keeping usage readable even when validation fails.
    pub fn finish_in_place(&mut self) -> Result<()> {
        if !self.is_done() {
            if !self.events.line.is_empty() {
                self.events.end_line(&mut self.report)?;
            }
            self.events.dispatch(&mut self.report)?;
            // Some servers close after the finish_reason and optional usage, without [DONE].
            self.report.ensure_complete()?;
            self.report.done = true;
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<Option<Value>> {
        self.finish_in_place()?;
        Ok(self.report.usage)
    }
}

#[derive(Debug, Default)]
struct ToolCall {
    id: String,
    name: String,
    arguments: String,
}

impl ToolCall {
    fn size(&self) -> usize {
        self.id.len() + self.name.len() + self.arguments.len()
    }

    fn append(&mut self, call: &Value) -> Result<()> {
        if !call.is_object() {
            return Err(invalid("invalid tool call in upstream SSE"));
        }
        if string_field(call, "type")?.is_some_and(|s| s != "function") {
            return Err(invalid("unsupported tool call type in upstream SSE"));
        }
        if let Some(id) = string_field(call, "id")?.filter(|s| !s.is_empty()) {
            if !self.id.is_empty() && id != self.id {
                return Err(invalid("upstream reused a tool index for a different call"));
            }
            self.id = id.to_owned();
        }
        let function = &call["function"];
        if !function.is_null() && !function.is_object() {
            return Err(invalid("invalid tool call function in upstream SSE"));
        }
        self.name
            .push_str(string_field(function, "name")?.unwrap_or_default());
        self.arguments
            .push_str(string_field(function, "arguments")?.unwrap_or_default());
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        if self.id.trim().is_empty()
            || self.name.trim().is_empty()
            || !serde_json::from_str::<Value>(&self.arguments).is_ok_and(|v| v.is_object())
        {
            return Err(invalid("incomplete or invalid upstream function call"));
        }
        Ok(())
    }

    fn into_json(self) -> Value {
        json!({
            "id": self.id,
            "type": "function",
            "function": {"name": self.name, "arguments": self.arguments},
        })
    }
}

#[derive(Debug, Default)]
struct Choice {
    role: Option<String>,
    content: String,
    reasoning: String,
    refusal: String,
    calls: BTreeMap<u64, ToolCall>,
    finish_reason: String,
}

impl Choice {
    fn append(&mut self, delta: &Value) -> Result<()> {
        if let Some(role) = string_field(delta, "role")?.filter(|s| !s.is_empty()) {
            self.role = Some(role.to_owned());
        }
        self.content
            .push_str(string_field(delta, "content")?.unwrap_or_default());
        self.refusal
            .push_str(string_field(delta, "refusal")?.unwrap_or_default());
        let reasoning =
            string_field(delta, "reasoning_content")?.or(string_field(delta, "reasoning")?);
        self.reasoning.push_str(reasoning.unwrap_or_default());
        Ok(())
    }

    fn finish(self, index: u64) -> Value {
        let mut message = Map::new();
        message.insert(
            "role".into(),
            Value::String(self.role.unwrap_or_else(|| "assistant".into())),
        );
        let content =
            if self.content.is_empty() && (!self.calls.is_empty() || !self.refusal.is_empty()) {
                Value::Null
            } else {
                Value::String(self.content)
            };
        message.insert("content".into(), content);
        if !self.reasoning.is_empty() {
            message.insert("reasoning_content".into(), Value::String(self.reasoning));
        }
        if !self.refusal.is_empty() {
            message.insert("refusal".into(), Value::String(self.refusal));
        }
        if !self.calls.is_empty() {
            let calls = self.calls.into_values().map(ToolCall::into_json).collect();
            message.insert("tool_calls".into(), Value::Array(calls));
        }
        json!({"index":index, "message":message, "finish_reason":self.finish_reason})
    }
}

#[derive(Debug, Default)]
struct Reply {
    id: Option<String>,
    model: Option<String>,
    created: Option<i64>,
    choices: BTreeMap<u64, Choice>,
}

impl Reply {
    fn metadata(&mut self, frame: &Value) {
        if self.id.is_none() {
            self.id = frame["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
        if let Some(model) = frame["model"].as_str().filter(|s| !s.is_empty()) {
            self.model = Some(model.to_owned());
        }
        self.created = self.created.or_else(|| frame["created"].as_i64());
    }

    fn finish(self, usage: Option<Value>) -> Value {
        let choices = self
            .choices
            .into_iter()
            .map(|(index, choice)| choice.finish(index))
            .collect();
        let mut root = json!({
            "id": self.id.unwrap_or_else(|| format!("chatcmpl-{}", uuid::Uuid::new_v4().simple())),
            "object": "chat.completion",
            "created": self.created.unwrap_or_else(|| chrono::Utc::now().timestamp()),
            "model": self.model.unwrap_or_else(|| "workbuddy".into()),
        });
        root["choices"] = Value::Array(choices);
        if let Some(usage) = usage {
            root["usage"] = usage;
        }
        root
    }
}

/// Aggregate a streamed chat response without merging distinct candidate or tool indices.
#[derive(Debug)]
pub struct SseAggregator {
    observer: SseObserver,
    bytes: usize,
}

impl Default for SseAggregator {
    fn default() -> Self {
        Self::new(None)
    }
}

impl SseAggregator {
    pub fn new(fallback_model: Option<String>) -> Self {
        let mut observer = SseObserver::default();
        observer.report.reply = Some(Reply {
            model: fallback_model,
            ..Reply::default()
        });
        Self { observer, bytes: 0 }
    }

    pub fn push_bytes(&mut self, chunk: &[u8]) -> Result<()> {
        if self.observer.is_done() {
            return Ok(());
        }
        self.bytes = self.bytes.saturating_add(chunk.len());
        if self.bytes > MAX_AGGREGATE_BYTES {
            return Err(invalid("upstream SSE exceeds the 32 MiB aggregation limit"));
        }
        self.observer.push_bytes(chunk)
    }

    pub fn usage(&self) -> Option<&Value> {
        self.observer.usage()
    }

    pub fn is_done(&self) -> bool {
        self.observer.is_done()
    }

    fn notify_usage(&mut self, callback: &mut impl FnMut(&Value)) {
        if std::mem::take(&mut self.observer.report.usage_updated)
            && let Some(usage) = self.usage()
        {
            callback(usage);
        }
    }

    pub fn finish(mut self) -> Result<Value> {
        self.observer.finish_in_place()?;
        let report = self.observer.report;
        Ok(report
            .reply
            .expect("aggregator always collects a reply")
            .finish(report.usage))
    }
}

/// Stop at the `[DONE]` event even when the server keeps the HTTP connection open.
pub async fn aggregate_sse_stream<S, E>(stream: S, fallback_model: Option<String>) -> Result<Value>
where
    S: Stream<Item = std::result::Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    aggregate_sse_stream_with_usage(stream, fallback_model, |_| {}).await
}

/// Forward the latest usage for each input chunk, including a report received before
/// a transport failure, cancellation, or invalid terminal event.
pub async fn aggregate_sse_stream_with_usage<S, E, F>(
    mut stream: S,
    fallback_model: Option<String>,
    mut callback: F,
) -> Result<Value>
where
    S: Stream<Item = std::result::Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
    F: FnMut(&Value),
{
    let mut agg = SseAggregator::new(fallback_model);
    while let Some(item) = stream.next().await {
        let bytes = item.map_err(|_| invalid("error reading upstream SSE stream"))?;
        let result = agg.push_bytes(&bytes);
        agg.notify_usage(&mut callback);
        result?;
        if agg.is_done() {
            break;
        }
    }
    let result = agg.observer.finish_in_place();
    agg.notify_usage(&mut callback);
    result?;
    agg.finish()
}
