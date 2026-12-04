#![cfg(test)]

use std::future::{Future, ready};

use betterlite_anthropic::anthropic_capability_catalog::OptionalParams;
use betterlite_anthropic::anthropic_capability_catalog::thinking::ThinkingError;
use betterlite_anthropic::capabilities::reasoning::ReasoningEffortError;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_prompts::arguments::json::{Json, Object};

use super::{
    GemmaStreamError, NativeMessagesBinding, PROVIDER, gemma_stream_factory as build_gemma_stream,
};
use crate::api::messages_native_transform::capabilities::{
    LegacyShapes, Thinking, ThinkingCapabilities,
};
use crate::api::response_chat_dispatch::input::StreamStamps;
use crate::api::vertex_messages::VertexMessagesOverrides;

const MID_SYSTEM: &str = "supports_mid_conversation_system";
const MODEL: &str = "claude-sonnet-4-6";

fn json(text: &str) -> Json {
    serde_json::from_str(text).expect("the test JSON parses")
}

fn messages() -> Vec<Json> {
    vec![
        json(
            r#"{"role":"system","content":[{"type":"text","text":"x-anthropic-billing-header: abc"},{"type":"text","text":"kept"}]}"#,
        ),
        json(
            r#"{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral","scope":"global"}}]}"#,
        ),
    ]
}

fn params() -> Object {
    match json(r#"{"max_tokens":64}"#) {
        Json::Object(fields) => fields,
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            panic!("the test params are an object")
        }
    }
}

struct FakeCapabilities {
    mid_system: bool,
    asked: Vec<(String, String)>,
}

impl ThinkingCapabilities for FakeCapabilities {
    fn supports(
        &mut self,
        _model: &str,
        key: &str,
        provider: &str,
    ) -> impl Future<Output = bool> + Send {
        let question = (key.to_owned(), provider.to_owned());
        self.asked.push(question);
        ready(self.mid_system && key == MID_SYSTEM)
    }

    fn map_effort<'seam>(
        &'seam mut self,
        _model: &'seam str,
        _effort: &'seam str,
        _provider: &'seam str,
    ) -> impl Future<Output = Result<Option<Thinking>, ReasoningEffortError>> + Send + 'seam {
        ready(Ok(None))
    }

    fn validate_effort(
        &mut self,
        _model: &str,
        _effort: Option<&str>,
        _provider: &str,
    ) -> impl Future<Output = Option<String>> + Send {
        ready(None)
    }

    fn supports_effort_param(
        &mut self,
        _model: &str,
        _provider: &str,
    ) -> impl Future<Output = bool> + Send {
        ready(false)
    }

    fn drop_disabled_thinking(
        &mut self,
        _model: &str,
        _params: &mut OptionalParams,
        _provider: &str,
    ) -> impl Future<Output = bool> + Send {
        ready(false)
    }

    fn translate_legacy_thinking<'seam>(
        &'seam mut self,
        _request: &'seam mut LegacyShapes<'seam>,
    ) -> impl Future<Output = Result<(), ThinkingError>> + Send + 'seam {
        ready(Ok(()))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the override failed")]
struct OverrideFailure;

#[derive(Default)]
struct RecordingOverrides {
    calls: usize,
    seen: Option<Object>,
}

impl VertexMessagesOverrides for RecordingOverrides {
    type Error = OverrideFailure;

    fn apply<'body>(
        &'body mut self,
        body: &'body mut Object,
        _model: &'body str,
    ) -> impl Future<Output = Result<(), OverrideFailure>> + Send + 'body {
        self.calls = self.calls.saturating_add(1);
        self.seen = Some(body.clone());
        body.insert(
            "anthropic_version".to_owned(),
            Json::Text("vertex-2023-10-16".to_owned()),
        );
        body.shift_remove("model");
        ready(Ok(()))
    }
}

fn carries_scope(value: &Json) -> bool {
    match value {
        Json::Object(fields) => fields.iter().any(|(key, field_value)| {
            (key == "cache_control"
                && field_value
                    .as_object()
                    .is_some_and(|control| control.contains_key("scope")))
                || carries_scope(field_value)
        }),
        Json::List(items) => items.iter().any(carries_scope),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) => false,
    }
}

#[tokio::test]
async fn native_messages_binding() {
    let mut capabilities = FakeCapabilities {
        mid_system: false,
        asked: Vec::new(),
    };
    let mut overrides = RecordingOverrides::default();
    let binding = NativeMessagesBinding {
        model: MODEL,
        messages: messages(),
        optional_params: params(),
    };
    let body = binding
        .adapt(&mut capabilities, &mut overrides)
        .await
        .expect("the binding adapts");
    // the parent hoisted the leading system turn and filtered its billing block
    assert_eq!(
        body.get("system"),
        Some(&json(r#"[{"type":"text","text":"kept"}]"#))
    );
    // the parent removed the system turn and the cache scope, leaving the user turn
    assert_eq!(
        body.get("messages"),
        Some(&json(
            r#"[{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]}]"#
        ))
    );
    // the Vertex override ran on the normalized body and versioned it
    assert_eq!(
        body.get("anthropic_version"),
        Some(&json(r#""vertex-2023-10-16""#))
    );
    assert!(!body.contains_key("model"));
    assert_eq!(overrides.calls, 1);
    let seen = overrides.seen.expect("the override ran on the body");
    assert!(seen.contains_key("system"));
    assert!(!seen.values().any(carries_scope));
    assert!(seen.contains_key("model"));
    assert!(
        capabilities
            .asked
            .contains(&(MID_SYSTEM.to_owned(), PROVIDER.to_owned()))
    );
}

fn reply() -> ChatResponse {
    serde_json::from_str(
        r#"{
            "id": "chatcmpl-gemma",
            "object": "chat.completion",
            "created": 1700000000,
            "model": "gemma-3-12b-it",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "hello"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
        }"#,
    )
    .expect("a chat reply")
}

#[tokio::test]
async fn gemma_stream_factory() {
    let response = reply();
    let mut stream = build_gemma_stream(
        &response,
        PROVIDER,
        "gemma-3-12b-it",
        StreamStamps::default(),
    )
    .expect("the completed reply replays as a stream");
    let chunk = stream
        .next()
        .await
        .expect("the chunk is readable")
        .expect("the replay yields its content chunk");
    let text = serde_json::to_string(&chunk).expect("the chunk serializes");
    assert!(text.contains("chat.completion.chunk"));
    assert!(text.contains("\"delta\""));
    assert!(text.contains("hello"));
    assert!(text.contains("\"finish_reason\":null"));
    let closing = stream
        .next()
        .await
        .expect("the closing chunk is readable")
        .expect("the wrapper yields the finish reason after the content");
    let terminal = serde_json::to_string(&closing).expect("the closing chunk serializes");
    assert!(terminal.contains("chat.completion.chunk"));
    assert!(terminal.contains("\"finish_reason\":\"stop\""));
    assert!(stream.next().await.expect("the end is readable").is_none());
}

#[test]
fn a_reply_the_port_shape_cannot_read_is_named() {
    let mut response = reply();
    let Some(choice) = response.choices.first_mut() else {
        panic!("the fixture carries one choice");
    };
    // the port's logprobs are typed, so a provider payload of another shape cannot replay
    choice.logprobs = Some(serde_json::json!("not logprobs"));
    let error = build_gemma_stream(
        &response,
        PROVIDER,
        "gemma-3-12b-it",
        StreamStamps::default(),
    )
    .err()
    .expect("a string logprobs payload does not become the port choice");
    assert!(matches!(error, GemmaStreamError::Convert { .. }));
}
