use bytes::Bytes;
use futures_util::{StreamExt, stream};
use loopbuddy_core::{
    error::{BridgeError, Result},
    normalize::prepare_chat_body,
    sse::{SseAggregator, SseObserver, aggregate_sse_stream, aggregate_sse_stream_with_usage},
};
use serde_json::{Value, json};
use std::time::Duration;

const COMPLETE: &[u8] =
    b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n";
const DONE: &[u8] = b"data: [DONE]\n\n";

fn aggregate<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> Result<Value> {
    let mut agg = SseAggregator::new(Some("sample".into()));
    for part in parts {
        agg.push_bytes(part)?;
    }
    agg.finish()
}

fn observer_result(input: &[u8]) -> Result<Option<Value>> {
    let mut observer = SseObserver::default();
    observer.push_bytes(input)?;
    observer.finish()
}

#[test]
fn every_byte_boundary_preserves_utf8_in_content_and_tool_arguments() {
    let wire = concat!(
        "data: {\"id\":\"x\",\"created\":1,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"你好🌙\",\"tool_calls\":[{\"index\":0,\"id\":\"a\",\"type\":\"function\",\"function\":{\"name\":\"weather\",\"arguments\":\"{\\\"city\\\":\\\"上海\\\"}\"}}]}}]}\r\n\r\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n"
    ).as_bytes();
    let expected = aggregate([wire]).unwrap();
    let msg = &expected["choices"][0]["message"];
    assert_eq!(msg["content"], "你好🌙");
    assert_eq!(
        msg["tool_calls"][0]["function"]["arguments"],
        r#"{"city":"上海"}"#
    );
    for split in 1..wire.len() {
        assert_eq!(
            aggregate([&wire[..split], &wire[split..]]).unwrap(),
            expected,
            "split {split}"
        );
    }
    assert_eq!(aggregate(wire.chunks(1)).unwrap(), expected);
}

#[test]
fn observer_and_aggregator_accept_multiline_events_and_usage_tail() {
    let response = concat!(
        "\u{feff}: hello\r\nid: ignore\r\n",
        "event: message\r\ndata: {\"choices\":[\r\n",
        "data: {\"delta\":{\"content\":\"🌙\"},\"finish_reason\":\"stop\"}]}\r\n\r\n",
        ": keepalive\n\ndata: {\"choices\":[],\"usage\":{\"total_tokens\":7}}\r\r",
        "data: [DONE]\n\n"
    );
    let mut observer = SseObserver::default();
    for byte in response.as_bytes().chunks(1) {
        observer.push_bytes(byte).unwrap();
    }
    assert!(observer.is_done());
    let usage = observer.finish().unwrap().unwrap();
    assert_eq!(usage, json!({"total_tokens":7}));
    let out = aggregate(response.as_bytes().chunks(1)).unwrap();
    assert_eq!(out["usage"], usage);
    assert_eq!(out["choices"][0]["message"]["content"], "🌙");
}

#[test]
fn empty_malformed_and_truncated_streams_never_become_successes() {
    for raw in [
        "",
        ": keepalive\n\n",
        "data: [DONE]\n\n",
        "data: {\"choices\":[],\"usage\":{}}\n\n",
        "data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {broken}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"半句\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"半句\"}}]}\n\ndata: [DONE]\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{}},{\"index\":1,\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"error\":{\"message\":\"busy\"}}\n\n",
        "{\"error\":{\"message\":\"busy\"}}",
        "event: error\ndata: {}\n\n",
    ] {
        assert!(
            matches!(
                aggregate([raw.as_bytes()]),
                Err(BridgeError::Upstream { status: 502, .. })
            ),
            "{raw}"
        );
        assert!(observer_result(raw.as_bytes()).is_err(), "{raw}");
    }
    for bad in [
        b"data: \xff\n\n".as_slice(),
        b"data: {broken}\n\n",
        b"data: {}\n\n",
    ] {
        let input = [COMPLETE, bad, DONE].concat();
        assert!(aggregate([input.as_slice()]).is_err());
        assert!(observer_result(&input).is_err());
    }
}

#[test]
fn finish_reason_allows_eof_and_preserves_empty_text() {
    let raw = br#"data: {"model":"m","choices":[{"message":{"role":"assistant","content":""},"finish_reason":"stop"}]}"#;
    let response = aggregate([raw.as_slice()]).unwrap();
    assert_eq!(response["model"], "m");
    assert_eq!(response["choices"][0]["message"]["content"], "");
    assert_eq!(observer_result(raw).unwrap(), None);
    let capped = br#"data: {"choices":[{"delta":{"content":"half"},"finish_reason":"length"}]}"#;
    assert_eq!(
        aggregate([capped.as_slice()]).unwrap()["choices"][0]["finish_reason"],
        "length"
    );
}

#[test]
fn parallel_tools_and_candidates_keep_independent_indices() {
    let first = json!({"choices":[
        {"index":1,"delta":{"reasoning":"thinking", "content":"B"}},
        {"index":0,"delta":{"tool_calls":[
            {"index":1,"id":"b","function":{"name":"first","arguments":"{"}},
            {"index":0,"id":"a","function":{"name":"weather","arguments":"{\"city\":"}}
        ]}}
    ]});
    let second = json!({"choices":[{"index":0,"delta":{"tool_calls":[
        {"index":0, "function":{"arguments":"\"上海\"}"}},
        {"index":1, "function":{"name":"_step","arguments":"}"}}
    ]},"finish_reason":"tool_calls"}]});
    let last = json!({"choices":[{"index":1,"delta":{"content":"!"},"finish_reason":"stop"}]});
    let wire = format!("data: {first}\n\ndata: {second}\n\ndata: {last}\n\ndata: [DONE]\n\n");
    assert!(observer_result(wire.as_bytes()).is_ok());
    let out = aggregate(wire.as_bytes().chunks(3)).unwrap();
    let choices = out["choices"].as_array().unwrap();
    assert_eq!(choices.len(), 2);
    assert_eq!(choices[0]["index"], 0);
    assert!(choices[0]["message"]["content"].is_null());
    assert_eq!(choices[0]["finish_reason"], "tool_calls");
    assert_eq!(
        choices[0]["message"]["tool_calls"],
        json!([
            {"id":"a","type":"function","function":{"name":"weather","arguments":"{\"city\":\"上海\"}"}},
            {"id":"b","type":"function","function":{"name":"first_step","arguments":"{}"}}
        ])
    );
    assert_eq!(choices[1]["index"], 1);
    assert_eq!(choices[1]["message"]["content"], "B!");
    assert_eq!(choices[1]["message"]["reasoning_content"], "thinking");
    assert_eq!(choices[1]["finish_reason"], "stop");
}

#[test]
fn incomplete_or_truncated_tool_calls_fail_aggregation() {
    for (reason, id, name, args) in [
        ("length", "a", "weather", "{}"),
        ("tool_calls", "a", "weather", "{\"city\":"),
        ("tool_calls", "a", "weather", "[]"),
        ("tool_calls", "a", "weather", ""),
        ("tool_calls", "", "weather", "{}"),
        ("tool_calls", "a", "", "{}"),
    ] {
        let call = json!({"id":id,"function":{"name":name,"arguments":args}});
        let frame = json!({"choices":[{"delta":{"tool_calls":[call]},"finish_reason":reason}]});
        let wire = format!("data: {frame}\n\ndata: [DONE]\n\n");
        assert!(aggregate([wire.as_bytes()]).is_err(), "{wire}");
        assert!(observer_result(wire.as_bytes()).is_err(), "{wire}");
    }
}

#[tokio::test]
async fn done_stops_reading_an_open_connection_and_transport_errors_propagate() {
    let hanging = stream::iter([Ok::<_, &str>(Bytes::from([COMPLETE, DONE].concat()))])
        .chain(stream::pending());
    let out = tokio::time::timeout(Duration::from_secs(1), aggregate_sse_stream(hanging, None))
        .await
        .expect("must stop at [DONE]")
        .unwrap();
    assert_eq!(out["choices"][0]["message"]["content"], "ok");
    let broken = stream::iter([Ok(Bytes::from_static(COMPLETE)), Err("read failed")]);
    assert!(aggregate_sse_stream(broken, None).await.is_err());
}

#[test]
fn limits_apply_to_unfinished_lines_and_total_aggregate_size() {
    let line = vec![b'x'; 1024 * 1024 + 1];
    assert!(SseObserver::default().push_bytes(&line).is_err());
    let mut comments = vec![b':'; 1024 * 1024];
    *comments.last_mut().unwrap() = b'\n';
    let mut agg = SseAggregator::default();
    for _ in 0..32 {
        agg.push_bytes(&comments).unwrap();
    }
    assert!(agg.push_bytes(COMPLETE).is_err());
}

#[test]
fn normalization_preserves_verbatim_history_and_multipart_prompts() {
    let text = "OpenClaw/ClawHub/OPENCLAW/openclaw/clawhub";
    let original = json!({"messages":[
        {"role":"developer","content":[{"type":"text","text":text}]},
        {"role":"system","content":text},
        {"role":"assistant","content":text},
        {"role":"user","content":text},
        {"role":"tool","content":text,"tool_call_id":"a"}
    ]});
    let mut expected = original["messages"].clone();
    expected[0]["role"] = json!("system");
    for global in [false, true] {
        let out = prepare_chat_body(original.clone(), global);
        assert_eq!(out["messages"], expected);
        assert_eq!(out["stream"], true);
    }
}

#[test]
fn explicit_errors_are_distinct_from_invalid_or_missing_terminals() {
    for (frame, explicit) in [
        (r#"data: {"error":{"message":"busy"}}"#, true),
        ("event: error\ndata: {\"message\":\"busy\"}", true),
        (
            r#"data: {"choices":[{"delta":{"content":"partial"}}]}"#,
            false,
        ),
        ("data: [DONE]", false),
        ("data: {broken}", false),
    ] {
        let mut reader = SseObserver::default();
        reader
            .push_bytes(b"data: {\"usage\":{\"total_tokens\":23}}\n\n")
            .unwrap();
        assert_eq!(reader.usage(), Some(&json!({"total_tokens":23})));
        reader.push_bytes(frame.as_bytes()).unwrap();
        assert!(reader.finish_in_place().is_err());
        assert_eq!(reader.has_explicit_error(), explicit);
        assert_eq!(reader.usage(), Some(&json!({"total_tokens":23})));
    }
}

#[tokio::test]
async fn aggregate_notifies_usage_even_if_a_later_read_or_terminal_fails() {
    let usage = b"data: {\"choices\":[],\"usage\":{\"total_tokens\":19}}\n\n";
    for wire in [
        vec![Ok(Bytes::from_static(usage)), Err("unexpected EOF")],
        vec![Ok(Bytes::from([usage.as_slice(), DONE].concat()))],
        vec![Ok(Bytes::from_static(
            br#"data: {"error":{"message":"busy"},"usage":{"total_tokens":19}}"#,
        ))],
    ] {
        let mut observed = vec![];
        let result =
            aggregate_sse_stream_with_usage(stream::iter(wire), None, |u| observed.push(u.clone()))
                .await;
        assert!(result.is_err());
        assert_eq!(observed, vec![json!({"total_tokens":19})]);
    }
}

#[test]
fn a_separate_finish_marker_can_complete_an_explicitly_empty_text_delta() {
    let wire = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"\"}}]}\n\n",
        "data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    )
    .as_bytes();
    assert!(observer_result(wire).is_ok());
    let result = aggregate(wire.chunks(1)).unwrap();
    assert_eq!(result["choices"][0]["message"]["content"], "");
}

#[tokio::test]
async fn empty_usage_tail_cannot_erase_token_counts_regardless_of_transport_chunks() {
    for (usage, tail) in [
        (json!({"total_tokens":17}), json!({})),
        (
            json!({"prompt_tokens":7,"completion_tokens":10}),
            json!({"input_tokens":2}),
        ),
        (json!({"total_tokens":0}), json!({"total_tokens":null})),
    ] {
        let prefix = format!("data: {{\"choices\":[],\"usage\":{usage}}}\n\n");
        let suffix = format!("data: {{\"usage\":{tail}}}\n\ndata: [DONE]\n\n");
        let input = [COMPLETE, prefix.as_bytes(), suffix.as_bytes()].concat();
        for chunks in [
            vec![input.as_slice()],
            vec![COMPLETE, prefix.as_bytes(), suffix.as_bytes()],
        ] {
            let mut observer = SseObserver::default();
            for chunk in &chunks {
                observer.push_bytes(chunk).unwrap();
            }
            assert_eq!(observer.finish().unwrap().as_ref(), Some(&usage));
            let mut seen = vec![];
            let stream = stream::iter(
                chunks
                    .into_iter()
                    .map(|chunk| Ok::<_, &str>(Bytes::copy_from_slice(chunk))),
            );
            let result = aggregate_sse_stream_with_usage(stream, None, |v| seen.push(v.clone()))
                .await
                .unwrap();
            assert_eq!(result["usage"], usage);
            assert_eq!(seen, std::slice::from_ref(&usage));
        }
    }
    let replacement =
        b"data: {\"usage\":{\"total_tokens\":17}}\n\ndata: {\"usage\":{\"total_tokens\":23}}\n\n";
    let result = aggregate([COMPLETE, replacement.as_slice(), DONE]).unwrap();
    assert_eq!(result["usage"]["total_tokens"], 23);
}
