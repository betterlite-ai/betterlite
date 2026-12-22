use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use indexmap::IndexMap;
use tokio::sync::mpsc;

use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::stream::{StreamCall, VendorStream};
use crate::guardrail_dispatch::tests::NoAssembly;

pub(super) const FIRST_CHUNK: &str = r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]}"#;
pub(super) const SECOND_CHUNK: &str = r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"gpt-4o","choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":"stop"}]}"#;
pub(super) const CHAT_DATA: &str =
    r#"{"model":"gpt","messages":[{"role":"user","content":"hello"}]}"#;
pub(super) const STREAM_DATA: &str =
    r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hello"}],"metadata":{}}"#;
pub(super) const CHAT_RESULT: &str = r#"{"id":"c1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"there"}}]}"#;
pub(super) const LOGGING_KWARGS: &str = r#"{"model":"gpt","messages":[{"role":"user","content":"hello"}],"litellm_params":{"metadata":{"user_api_key_user_id":"user-1"}}}"#;
pub(super) const LOGGING_RESULT: &str = r#"{"id":"c1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"hi there"}}]}"#;

pub(super) fn value(json: &str) -> GuardrailValue {
    serde_json::from_str(json).unwrap()
}

pub(super) fn object(json: &str) -> Object {
    serde_json::from_str(json).unwrap()
}

pub(super) fn chunk_items() -> Vec<StreamItem> {
    vec![
        StreamItem::Json(value(FIRST_CHUNK)),
        StreamItem::Json(value(SECOND_CHUNK)),
    ]
}

pub(super) fn detail_text<'detail>(
    detail: &'detail IndexMap<String, GuardrailValue>,
    key: &str,
) -> Option<&'detail str> {
    let Some(GuardrailValue::Text(text)) = detail.get(key) else {
        return None;
    };
    Some(text)
}

pub(super) fn http_failure<T>(
    result: Result<T, GuardrailFailure>,
) -> (u16, IndexMap<String, GuardrailValue>) {
    let Err(GuardrailFailure::HttpObject { status, detail }) = result else {
        panic!("expected an HTTP object failure");
    };
    (status, detail)
}

pub(super) fn http_plain_failure<T>(result: Result<T, GuardrailFailure>) -> (u16, String) {
    let Err(GuardrailFailure::Http { status, detail }) = result else {
        panic!("expected an HTTP failure");
    };
    (status, detail)
}

pub(super) fn other_failure<T>(result: Result<T, GuardrailFailure>) -> String {
    let Err(GuardrailFailure::Other(message)) = result else {
        panic!("expected an other failure");
    };
    message
}

pub(super) fn response_content(response: &GuardrailValue) -> Option<String> {
    let GuardrailValue::Object(fields) = response else {
        return None;
    };
    let Some(GuardrailValue::Array(choices)) = fields.get("choices") else {
        return None;
    };
    let Some(GuardrailValue::Object(choice)) = choices.first() else {
        return None;
    };
    let Some(GuardrailValue::Object(message)) = choice.get("message") else {
        return None;
    };
    let Some(GuardrailValue::Text(text)) = message.get("content") else {
        return None;
    };
    Some(text.clone())
}

pub(super) fn last_user_content(data: &Object) -> Option<String> {
    let Some(GuardrailValue::Array(messages)) = data.get("messages") else {
        return None;
    };
    for message in messages.iter().rev() {
        let GuardrailValue::Object(fields) = message else {
            continue;
        };
        if matches!(fields.get("role"), Some(GuardrailValue::Text(role)) if role == "user") {
            let Some(GuardrailValue::Text(text)) = fields.get("content") else {
                return None;
            };
            return Some(text.clone());
        }
    }
    None
}

pub(super) fn applied_guardrails(data: &Object) -> Vec<String> {
    let bucket = match data.get("litellm_metadata") {
        Some(GuardrailValue::Object(fields)) => Some(fields),
        None | Some(_) => match data.get("metadata") {
            Some(GuardrailValue::Object(fields)) => Some(fields),
            None | Some(_) => None,
        },
    };
    let Some(metadata) = bucket else {
        return Vec::new();
    };
    let Some(GuardrailValue::Array(items)) = metadata.get("applied_guardrails") else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let GuardrailValue::Text(text) = item else {
                return None;
            };
            Some(text.clone())
        })
        .collect()
}

pub(super) async fn run_pre(
    live: &LiveGuardrail,
    caller: &UserAPIKeyAuth,
    data: &mut Object,
    call_type: &str,
) -> Result<Object, GuardrailFailure> {
    let outcome = live.pre_call(caller, data, call_type).await?;
    let PreCallOutcome::Data(returned) = outcome else {
        panic!("the vendor hook did not return the request data");
    };
    Ok(returned)
}

pub(super) async fn run_stream(
    live: &LiveGuardrail,
    key: &UserApiKey,
    data: &mut Object,
    items: Vec<StreamItem>,
) -> (Result<(), GuardrailFailure>, Vec<StreamItem>) {
    let capacity = items.len().saturating_mul(2).saturating_add(8);
    let (writer, input) = mpsc::channel(capacity);
    let (output, mut reader) = mpsc::channel(capacity);
    for item in items {
        writer.send(item).await.unwrap();
    }
    drop(writer);
    let stream: StreamCall<'_, NoAssembly> = StreamCall::Vendor(VendorStream {
        key,
        data,
        input,
        output,
    });
    let outcome = live.streaming_iterator(stream).await.map(|handed| {
        assert!(handed.is_none(), "the vendor handed the stream back");
    });
    let mut collected = Vec::new();
    while let Some(received) = reader.recv().await {
        collected.push(received);
    }
    (outcome, collected)
}
