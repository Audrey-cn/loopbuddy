use serde_json::{Map, Value, json};

/// Prepares an OpenAI chat completions JSON body for WorkBuddy's `/v2/chat/completions` endpoint.
///
/// Transformations applied:
/// 1. Forces `"stream": true` (our local server aggregates SSE when the caller asked for non-stream).
/// 2. Rewrites `"role": "developer"` -> `"role": "system"`.
/// 3. Drops `"reasoning_effort": "off"` (WorkBuddy rejects `"off"` while accepting standard levels).
/// 4. Flattens OpenAI `tool_choice` object shapes (`{"type":"auto"|"required"|"none"}` or
///    `{"type":"function","function":{"name":...}}`) into WorkBuddy's expected format.
/// 5. For the `global` (`workbuddy.ai`) region, prepends a default leading system message if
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

    // Only change the role. Existing prompts and conversation history must stay verbatim.
    if let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) {
        for msg in messages.iter_mut() {
            if msg.get("role").and_then(Value::as_str) == Some("developer") {
                msg["role"] = Value::String("system".to_string());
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
