#![cfg(test)]

use super::logging;
use axum::{
    Json,
    response::{IntoResponse as _, Response},
};
use betterlite_config::sections::settings::JsonValue;

macro_rules! json {
    (null) => {
        betterlite_config::sections::settings::JsonValue::Null
    };
    ({}) => {
        serde_json::from_str::<betterlite_config::sections::settings::JsonValue>("{}").unwrap()
    };
    ({$($key:literal : $value:tt),+ $(,)?}) => {
        betterlite_config::sections::settings::JsonValue::from_iter([
            $(($key, json!($value))),+
        ])
    };
    ([$($value:tt),* $(,)?]) => {
        betterlite_config::sections::settings::JsonValue::Array(vec![$(json!($value)),*])
    };
    (($value:expr)) => {
        serde_json::to_value(&$value).unwrap()
    };
    ($value:expr) => {
        serde_json::to_value(&$value).unwrap()
    };
}

pub(super) use json;

pub(super) fn model_reply(body: &JsonValue, first: bool) -> Response {
    let chat = body.get("messages").is_some();
    let created = 1_700_000_000_i64;
    let data = if chat {
        let (message, reason) = if first {
            let name = logging::chosen_name(body);
            let call =
                json!({"id":"call_1","type":"function","function":{"name":name,"arguments":"{}"}});
            (
                json!({"role":"assistant","tool_calls":[call]}),
                "tool_calls",
            )
        } else {
            (json!({"role":"assistant","content":"finished"}), "stop")
        };
        json!({"id":"chatcmpl-model","created":created,"model":"gpt-4o","object":"chat.completion","choices":[{"index":0_u64,"message":message,"finish_reason":reason}]})
    } else {
        let item = if first {
            json!({"id":"fc_1","type":"function_call","status":"completed","call_id":"call_1","name":"alpha-echo","arguments":"{}"})
        } else {
            json!({"id":"msg_1","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"finished","annotations":[]}]})
        };
        json!({"id":"resp_one","object":"response","created_at":created,"model":"gpt-4o","status":"completed","output":[item],"parallel_tool_calls":true,"tool_choice":"auto","tools":[],"usage":{"input_tokens":2_u64,"output_tokens":1_u64,"total_tokens":3_u64}})
    };
    if body["stream"] != true {
        return Json(data).into_response();
    }
    if chat {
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
        calls[0]["index"] = json!(0_u64);
    }
    let reason = choice["finish_reason"].take();
    data["object"] = json!("chat.completion.chunk");
    data["choices"] = json!([{"index":0_u64,"delta":delta,"finish_reason":null}]);
    let mut end = data.clone();
    if reason == "tool_calls" {
        data["provider_specific_fields"] = json!({"citations":["first"]});
        end["provider_specific_fields"] = serde_json::from_str(TERMINAL_PROVIDER_FIELDS).unwrap();
    }
    end["choices"] = json!([{"index":0_u64,"delta":{},"finish_reason":reason}]);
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
    sse(&[
        json!({"type":"response.created","response":start,"sequence_number":0_u64}),
        json!({"type":"response.output_item.added","output_index":0_u64,"item":item,"sequence_number":1_u64}),
        json!({"type":"response.output_item.done","output_index":0_u64,"item":item,"sequence_number":2_u64}),
        json!({"type":"response.completed","response":data,"sequence_number":3_u64}),
    ])
}
