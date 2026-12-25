use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use betterlite_guardrails::purview_dlp_evaluation::{
    MicrosoftPurviewDLPGuardrail, PurviewDlpGuardrailParams,
};
use indexmap::IndexMap;
use secrecy::SecretString;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::ports::CallerToolCalls;
use crate::guardrail_dispatch::stream::{StreamCall, VendorStream};
use crate::guardrail_dispatch::tests::NoAssembly;
use crate::guardrail_dispatch::tests::test_ports::ports;

use super::super::purview::assemble;
use super::fixtures::Fixture;
use super::test_ports::{base_for, one_mode};

pub(super) const FIRST_CHUNK: &str = r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]}"#;
pub(super) const SECOND_CHUNK: &str = r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"gpt-4o","choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":"stop"}]}"#;
pub(super) const CHAT_DATA: &str =
    r#"{"model":"gpt","messages":[{"role":"user","content":"hello"}]}"#;
pub(super) const STREAM_DATA: &str =
    r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hello"}],"metadata":{}}"#;
pub(super) const CHAT_RESULT: &str = r#"{"id":"c1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"there"}}]}"#;
pub(super) const LOGGING_KWARGS: &str = r#"{"model":"gpt","messages":[{"role":"user","content":"hello"}],"litellm_params":{"metadata":{"user_api_key_user_id":"user-1"}}}"#;
pub(super) const LOGGING_RESULT: &str = r#"{"id":"c1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"hi there"}}]}"#;
pub(super) const PURVIEW_PASSING: &str = r#"{"policyActions":[]}"#;
pub(super) const PURVIEW_BLOCKING: &str = "{\"policyActions\":[{\"@odata.type\":\"#microsoft.graph.restrictAccessAction\",\"action\":\"restrictAccess\",\"restrictionAction\":\"block\"}]}";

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
    if let Some(GuardrailValue::Text(text)) = detail.get(key) {
        return Some(text);
    }
    None
}

pub(super) fn map_text<'map>(
    fields: &'map BTreeMap<String, GuardrailValue>,
    key: &str,
) -> Option<&'map str> {
    let value = fields.get(key)?;
    let GuardrailValue::Text(text) = value else {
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

pub(super) fn sse_error(bytes: &[u8]) -> Object {
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    let body = text
        .strip_prefix("data: ")
        .unwrap()
        .strip_suffix("\n\n")
        .unwrap();
    let frame = object(body);
    let Some(GuardrailValue::Object(error)) = frame.get("error") else {
        panic!("SSE frame did not carry an error object");
    };
    error.clone()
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
    if let Some(GuardrailValue::Text(text)) = message.get("content") {
        return Some(text.clone());
    }
    None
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

pub(super) fn purview_guardrail(base: &str) -> MicrosoftPurviewDLPGuardrail {
    let params = PurviewDlpGuardrailParams {
        guardrail_name: "guard-purview".to_owned(),
        tenant_id: "tenant-1".to_owned(),
        client_id: "client-1".to_owned(),
        client_secret: SecretString::from("secret-1"),
        purview_app_name: None,
        user_id_field: None,
        timeout: Some(Duration::from_secs(5)),
    };
    let mut guard = MicrosoftPurviewDLPGuardrail::new(params, ports().client.client);
    guard.base.graph_api_base = base.to_owned();
    guard.base.login_authority = base.to_owned();
    guard.base.clock = fixed_clock;
    guard.base.new_id = Uuid::nil;
    guard
}

pub(super) fn fixed_clock() -> SystemTime {
    UNIX_EPOCH
        .checked_add(Duration::from_secs(1_000_000))
        .unwrap()
}

// Purview over the given tool-call store, so a test can seed one key's view first
pub(in crate::guardrail_dispatch) fn purview_live(
    base: &str,
    tool_calls: Arc<dyn CallerToolCalls>,
) -> LiveGuardrail {
    let mut settings = ports();
    settings.tool_calls = tool_calls;
    assemble(
        purview_guardrail(base),
        &settings,
        &base_for("guard-purview", one_mode("pre_call")),
    )
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Scan {
    activity: String,
    data: String,
}

#[derive(serde::Deserialize)]
pub(super) struct ProcessBody {
    #[serde(rename = "contentToProcess")]
    content_to_process: ContentToProcess,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ContentToProcess {
    content_entries: Vec<ContentEntry>,
    activity_metadata: ActivityMetadata,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ContentEntry {
    content: TextContent,
}

#[derive(serde::Deserialize)]
pub(super) struct TextContent {
    data: String,
}

#[derive(serde::Deserialize)]
pub(super) struct ActivityMetadata {
    activity: String,
}

pub(super) fn scans(fixture: &Fixture) -> Vec<Scan> {
    fixture
        .recorded()
        .iter()
        .filter(|entry| entry.path.ends_with("/processContent"))
        .map(|request| {
            let body: ProcessBody = serde_json::from_str(&request.body).unwrap();
            let process = body.content_to_process;
            let entry = process.content_entries.first().unwrap();
            Scan {
                activity: process.activity_metadata.activity,
                data: entry.content.data.clone(),
            }
        })
        .collect()
}

pub(super) fn scan(activity: &str, data: &str) -> Scan {
    Scan {
        activity: activity.to_owned(),
        data: data.to_owned(),
    }
}
