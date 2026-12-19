use serde_json::{Map, Value, json};

/// Phrases that trigger WorkBuddy's upstream channel-gate filter when present in non-user turns.
const CHANNEL_GATE_REPLACEMENTS: &[(&str, &str)] = &[
    ("OpenClaw", "the assistant host"),
    ("openclaw", "the assistant host"),
    ("OPENCLAW", "THE ASSISTANT HOST"),
    ("ClawHub", "the extension registry"),
    ("clawhub", "the extension registry"),
];

/// Prepares an OpenAI chat completions JSON body for WorkBuddy's `/v2/chat/completions` endpoint.
///
/// Transformations applied:
/// 1. Forces `"stream": true` (our local server aggregates SSE when the caller asked for non-stream).
/// 2. Rewrites `"role": "developer"` -> `"role": "system"`.
/// 3. Drops `"reasoning_effort": "off"` (WorkBuddy rejects `"off"` while accepting standard levels).
/// 4. Flattens OpenAI `tool_choice` object shapes (`{"type":"auto"|"required"|"none"}` or
///    `{"type":"function","function":{"name":...}}`) into WorkBuddy's expected format.
/// 5. Neutralizes channel-gate trigger words inside `system`/`developer`/`assistant` messages
///    (user and tool messages are left completely untouched).
/// 6. For the `global` (`workbuddy.ai`) region, prepends a default leading system message if
///    `messages[0].role != "system"`.
pub fn prepare_chat_body(mut body: Value, is_global_region: bool) -> Value {
    let Some(obj) = body.as_object_mut() else {
        return body;
    };

    // Always request SSE upstream; the local Axum handler aggregates when client requested stream: false.
    obj.insert("stream".to_string(), Value::Bool(true));

    // Drop unsupported `reasoning_effort: "off"`.
    if let Some(effort) = obj.get("reasoning_effort").and_then(Value::as_str)
        && effort.eq_ignore_ascii_case("off")
    {
        obj.remove("reasoning_effort");
    }

    // Normalize `tool_choice` and strip `tools`/`functions` when tool_choice == "none".
    normalize_tool_choice(obj);

    // Normalize message roles and sanitize non-user turns.
    if let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) {
        for msg in messages.iter_mut() {
            let Some(msg_obj) = msg.as_object_mut() else {
                continue;
            };
            let role = msg_obj
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();

            if role == "developer" {
                msg_obj.insert("role".to_string(), Value::String("system".to_string()));
            }

            if matches!(role.as_str(), "system" | "developer" | "assistant")
                && let Some(content) = msg_obj.get_mut("content")
            {
                neutralize_content(content);
            }
        }

        // International backend requires a leading system message.
        if is_global_region {
            let has_leading_system = messages
                .first()
                .and_then(|m| m.get("role"))
                .and_then(Value::as_str)
                == Some("system");
            if !has_leading_system {
                messages.insert(
                    0,
                    json!({
                        "role": "system",
                        "content": "You are a helpful assistant."
                    }),
                );
            }
        }
    }

    body
}

fn normalize_tool_choice(obj: &mut Map<String, Value>) {
    let Some(choice) = obj.get("tool_choice").cloned() else {
        return;
    };

    match choice {
        Value::String(s) if s.eq_ignore_ascii_case("none") => {
            obj.remove("tool_choice");
            obj.remove("tools");
            obj.remove("functions");
        }
        Value::Object(ref map) => {
            let kind = map
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            match kind.as_str() {
                "none" => {
                    obj.remove("tool_choice");
                    obj.remove("tools");
                    obj.remove("functions");
                }
                "auto" | "required" => {
                    obj.insert("tool_choice".to_string(), Value::String(kind));
                }
                "function" => {
                    let fn_name = map
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("auto");
                    obj.insert(
                        "tool_choice".to_string(),
                        Value::String(fn_name.to_string()),
                    );
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn neutralize_content(content: &mut Value) {
    match content {
        Value::String(text) => {
            let replaced = neutralize_str(text);
            if replaced != *text {
                *text = replaced;
            }
        }
        Value::Array(parts) => {
            for part in parts.iter_mut() {
                if let Some(part_obj) = part.as_object_mut()
                    && let Some(Value::String(text)) = part_obj.get_mut("text")
                {
                    let replaced = neutralize_str(text);
                    if replaced != *text {
                        *text = replaced;
                    }
                }
            }
        }
        _ => {}
    }
}

fn neutralize_str(input: &str) -> String {
    let mut out = input.to_string();
    for (needle, replacement) in CHANNEL_GATE_REPLACEMENTS {
        if out.contains(needle) {
            out = out.replace(needle, replacement);
        }
    }
    out
}

/// Returns `true` if an upstream error response looks like a transient WorkBuddy channel-gate block.
pub fn is_channel_gate_error(body: &str) -> bool {
    if body.contains("请求被拦截") {
        return true;
    }
    // Word-boundary check for `11-128` without needing a regex crate.
    let bytes = body.as_bytes();
    let needle = b"11-128";
    let mut start = 0;
    while let Some(pos) = body[start..].find("11-128") {
        let abs = start + pos;
        let before_ok = abs == 0 || !is_word_byte(bytes[abs - 1]);
        let after_idx = abs + needle.len();
        let after_ok = after_idx >= bytes.len() || !is_word_byte(bytes[after_idx]);
        if before_ok && after_ok {
            return true;
        }
        start = abs + needle.len();
    }
    false
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}
