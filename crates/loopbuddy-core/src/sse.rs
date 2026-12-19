use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

use crate::error::{BridgeError, Result};

/// Accumulator for a single streamed `tool_calls[index]` entry.
#[derive(Debug, Default, Clone)]
struct ToolCallAcc {
    id: String,
    kind: String,
    name: String,
    arguments: String,
}

/// Incremental SSE-to-OpenAI non-streaming `chat.completion` aggregator.
///
/// WorkBuddy's `/v2/chat/completions` always responds with SSE (`text/event-stream`).
/// When a local client sends `stream: false`, this aggregator consumes the upstream SSE frames
/// and produces a standard OpenAI `chat.completion` JSON object (including `content`,
/// `reasoning_content`, `tool_calls`, `finish_reason`, and `usage`).
#[derive(Debug, Default)]
pub struct SseAggregator {
    id: Option<String>,
    model: Option<String>,
    created: Option<i64>,
    role: String,
    content: String,
    reasoning_content: String,
    tool_calls: BTreeMap<usize, ToolCallAcc>,
    finish_reason: Option<String>,
    usage: Option<Value>,
    saw_chunk: bool,
    buffer: String,
}

impl SseAggregator {
    pub fn new(fallback_model: Option<String>) -> Self {
        Self {
            model: fallback_model,
            role: "assistant".to_string(),
            ..Self::default()
        }
    }

    /// Feeds raw UTF-8 chunk bytes from the upstream SSE stream.
    pub fn push_bytes(&mut self, chunk: &[u8]) -> Result<()> {
        let text = String::from_utf8_lossy(chunk);
        self.buffer.push_str(&text);

        // Drain complete lines; handle both `\r\n` and `\n`.
        while let Some(newline_pos) = self.buffer.find('\n') {
            let line = self.buffer[..newline_pos].trim_end_matches('\r').to_string();
            self.buffer.drain(..=newline_pos);
            self.process_line(&line)?;
        }
        Ok(())
    }

    /// Finalizes the buffered trailing line (if any) and builds the OpenAI `chat.completion` JSON.
    pub fn finish(mut self) -> Result<Value> {
        if !self.buffer.trim().is_empty() {
            let remaining = std::mem::take(&mut self.buffer);
            self.process_line(remaining.trim())?;
        }

        let mut message = Map::new();
        message.insert("role".to_string(), Value::String(self.role));

        if !self.content.is_empty() || self.tool_calls.is_empty() {
            message.insert("content".to_string(), Value::String(self.content));
        } else {
            message.insert("content".to_string(), Value::Null);
        }

        if !self.reasoning_content.is_empty() {
            message.insert(
                "reasoning_content".to_string(),
                Value::String(self.reasoning_content),
            );
        }

        if !self.tool_calls.is_empty() {
            let calls: Vec<Value> = self
                .tool_calls
                .into_values()
                .map(|acc| {
                    json!({
                        "id": acc.id,
                        "type": if acc.kind.is_empty() { "function" } else { acc.kind.as_str() },
                        "function": {
                            "name": acc.name,
                            "arguments": acc.arguments,
                        }
                    })
                })
                .collect();
            message.insert("tool_calls".to_string(), Value::Array(calls));
        }

        let created = self.created.unwrap_or_else(|| chrono::Utc::now().timestamp());
        let id = self
            .id
            .unwrap_or_else(|| format!("chatcmpl-{}", uuid::Uuid::new_v4().simple()));
        let model = self.model.unwrap_or_else(|| "workbuddy".to_string());
        let finish_reason = self.finish_reason.unwrap_or_else(|| "stop".to_string());

        let mut root = json!({
            "id": id,
            "object": "chat.completion",
            "created": created,
            "model": model,
            "choices": [
                {
                    "index": 0,
                    "message": Value::Object(message),
                    "finish_reason": finish_reason,
                }
            ]
        });

        if let Some(usage) = self.usage
            && let Some(obj) = root.as_object_mut()
        {
            obj.insert("usage".to_string(), usage);
        }

        Ok(root)
    }

    fn process_line(&mut self, line: &str) -> Result<()> {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            return Ok(());
        }

        let data = if let Some(rest) = trimmed.strip_prefix("data:") {
            rest.trim()
        } else if trimmed.starts_with('{') {
            // Some upstream errors arrive as raw JSON without `data:` prefix.
            trimmed
        } else {
            return Ok(());
        };

        if data.is_empty() || data == "[DONE]" {
            return Ok(());
        }

        let value: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(_) => return Ok(()),
        };

        // Surface explicit upstream error frames inside SSE streams.
        if let Some(err_obj) = value.get("error") {
            let msg = err_obj
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| err_obj.to_string());
            return Err(BridgeError::Upstream {
                status: 502,
                message: msg,
            });
        }

        self.saw_chunk = true;

        if self.id.is_none()
            && let Some(id) = value.get("id").and_then(Value::as_str)
            && !id.is_empty()
        {
            self.id = Some(id.to_string());
        }
        if let Some(model) = value.get("model").and_then(Value::as_str)
            && !model.is_empty()
        {
            self.model = Some(model.to_string());
        }
        if self.created.is_none()
            && let Some(created) = value.get("created").and_then(Value::as_i64)
        {
            self.created = Some(created);
        }
        if let Some(usage) = value.get("usage")
            && !usage.is_null()
        {
            self.usage = Some(usage.clone());
        }

        let Some(choices) = value.get("choices").and_then(Value::as_array) else {
            return Ok(());
        };
        let Some(first) = choices.first() else {
            return Ok(());
        };

        if let Some(reason) = first.get("finish_reason").and_then(Value::as_str)
            && !reason.is_empty()
        {
            self.finish_reason = Some(reason.to_string());
        }

        // Support both streaming `delta` and occasional full `message` chunks.
        let delta = first.get("delta").or_else(|| first.get("message"));
        let Some(delta_obj) = delta.and_then(Value::as_object) else {
            return Ok(());
        };

        if let Some(role) = delta_obj.get("role").and_then(Value::as_str)
            && !role.is_empty()
        {
            self.role = role.to_string();
        }
        if let Some(text) = delta_obj.get("content").and_then(Value::as_str) {
            self.content.push_str(text);
        }
        if let Some(reasoning) = delta_obj
            .get("reasoning_content")
            .or_else(|| delta_obj.get("reasoning"))
            .and_then(Value::as_str)
        {
            self.reasoning_content.push_str(reasoning);
        }

        if let Some(calls) = delta_obj.get("tool_calls").and_then(Value::as_array) {
            for (fallback_idx, call) in calls.iter().enumerate() {
                let idx = call
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|i| i as usize)
                    .unwrap_or(fallback_idx);
                let acc = self.tool_calls.entry(idx).or_default();

                if let Some(id) = call.get("id").and_then(Value::as_str)
                    && !id.is_empty()
                {
                    acc.id = id.to_string();
                }
                if let Some(kind) = call.get("type").and_then(Value::as_str)
                    && !kind.is_empty()
                {
                    acc.kind = kind.to_string();
                }
                if let Some(func) = call.get("function").and_then(Value::as_object) {
                    if let Some(name) = func.get("name").and_then(Value::as_str)
                        && !name.is_empty()
                    {
                        acc.name.push_str(name);
                    }
                    if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                        acc.arguments.push_str(args);
                    }
                }
            }
        }

        Ok(())
    }
}

/// Consumes an async stream of SSE byte chunks into a single OpenAI `chat.completion` JSON value.
pub async fn aggregate_sse_stream<S, E>(
    mut stream: S,
    fallback_model: Option<String>,
) -> Result<Value>
where
    S: Stream<Item = std::result::Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    let mut agg = SseAggregator::new(fallback_model);
    while let Some(item) = stream.next().await {
        let bytes = item.map_err(|err| BridgeError::Upstream {
            status: 502,
            message: format!("error reading upstream SSE stream: {err}"),
        })?;
        agg.push_bytes(&bytes)?;
    }
    agg.finish()
}
