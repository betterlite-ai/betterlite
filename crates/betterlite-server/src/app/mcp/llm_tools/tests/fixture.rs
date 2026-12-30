#![cfg(test)]

use super::{json, logging};
use axum::{
    Json,
    response::{IntoResponse as _, Response},
};
use betterlite_config::sections::settings::JsonValue;

pub(super) fn model_reply(body: &JsonValue, first: bool) -> Response {
    let chat = body.get("messages").is_some();
    let data = if chat {
        let mut reply = json!({
            "id":"chatcmpl-model","created":1700000000,"model":"gpt-4o","object":"chat.completion",
            "choices":[{"index":0,"message":{"role":"assistant","content":"finished"},"finish_reason":"stop"}]
        });
        if first {
            let choice = &mut reply["choices"][0];
            choice["message"] = json!({"role":"assistant","tool_calls":[
                {"id":"call_1","type":"function","function":{"arguments":"{}"}}
            ]});
            choice["message"]["tool_calls"][0]["function"]["name"] =
                JsonValue::from(logging::chosen_name(body));
            choice["finish_reason"] = json!("tool_calls");
        }
        reply
    } else {
        let mut reply = json!({
            "id":"resp_one","object":"response","created_at":1700000000,"model":"gpt-4o",
            "status":"completed","parallel_tool_calls":true,"tool_choice":"auto","tools":[],
            "usage":{"input_tokens":2,"output_tokens":1,"total_tokens":3}
        });
        reply["output"] = if first {
            json!([{"id":"fc_1","type":"function_call","status":"completed","call_id":"call_1","name":"alpha-echo","arguments":"{}"}])
        } else {
            json!([{"id":"msg_1","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"finished","annotations":[]}]}])
        };
        reply
    };
    if body["stream"] != true {
        Json(data).into_response()
    } else if chat {
        chat_events(data)
    } else {
        responses_events(&data)
    }
}
pub(super) const TERMINAL_PROVIDER_FIELDS: &str =
    r#"{"citations":["source"],"hidden_params":{},"id":"provider-id","created":1700000001}"#;
fn chat_events(mut data: JsonValue) -> Response {
    let choice = &mut data["choices"][0];
    let mut delta = choice["message"].take();
    if let Some(calls) = delta.get_mut("tool_calls") {
        calls[0]["index"] = json!(0);
    }
    let reason = choice["finish_reason"].take();
    data["object"] = json!("chat.completion.chunk");
    data["choices"] = json!([{"index":0,"finish_reason":null}]);
    data["choices"][0]["delta"] = delta;
    let mut end = data.clone();
    if reason == "tool_calls" {
        data["provider_specific_fields"] = json!({"citations":["first"]});
        end["provider_specific_fields"] = serde_json::from_str(TERMINAL_PROVIDER_FIELDS).unwrap();
    }
    end["choices"] = json!([{"index":0,"delta":{}}]);
    end["choices"][0]["finish_reason"] = reason;
    sse(&[data, end])
}
fn sse(events: &[JsonValue]) -> Response {
    use std::fmt::Write as _;
    let mut body = String::new();
    for event in events {
        write!(body, "data: {event}\n\n").unwrap();
    }
    body.push_str("data: [DONE]\n\n");
    ([("content-type", "text/event-stream")], body).into_response()
}
fn responses_events(data: &JsonValue) -> Response {
    let item = &data["output"][0];
    let mut start = data.clone();
    start["output"] = json!([]);
    start["status"] = json!("in_progress");
    let mut events = json!([
        {"type":"response.created","sequence_number":0},
        {"type":"response.output_item.added","output_index":0,"sequence_number":1},
        {"type":"response.output_item.done","output_index":0,"sequence_number":2},
        {"type":"response.completed","sequence_number":3}
    ]);
    events[0]["response"] = start;
    events[1]["item"] = item.clone();
    events[2]["item"] = item.clone();
    events[3]["response"] = data.clone();
    sse(events.as_array().unwrap())
}
