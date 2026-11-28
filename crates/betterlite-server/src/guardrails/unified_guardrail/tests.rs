#![cfg(test)]

pub(crate) mod support;

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::failure::UndeliverableStreamRewrite;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::{
    GlobalSkipFlags, GuardrailSkipFlags,
};
use betterlite_guardrails::guardrail_translation::{BaseTranslation as _, TranslationCall};

use crate::guardrails::anthropic_translation::process_stream::error::ProcessStreamError;
use crate::guardrails::chat_guardrail_translation::rewrites::error::RewriteError;
use crate::guardrails::chat_guardrail_translation::rewrites::rebuild_ended_stream::ChunkAssembler;
use crate::guardrails::chat_guardrail_translation::rewrites::response::ChatResponse;
use crate::guardrails::unified_chat::GuardrailToApply;
use crate::guardrails::unified_chat::anthropic::AnthropicTranslationError;
use crate::guardrails::unified_chat::chat::ChatTranslation;
use crate::guardrails::unified_chat::responses::ResponsesTranslationError;
use crate::guardrails::unified_guardrail::failures::AdapterFailure as _;
use crate::guardrails::unified_guardrail::tests::support::{
    FixedStamp, NoHook, no_call, principal, value,
};
use crate::guardrails::unified_guardrail::translation::UnifiedTranslation;

const TWO_CHOICE_STREAM: [&str; 3] = [
    r#"{"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "a", "function": {"name": "lookup", "arguments": ""}}]}}]}"#,
    r#"{"choices": [{"index": 1, "delta": {"tool_calls": [{"index": 0, "id": "b", "function": {"name": "lookup", "arguments": ""}}]}}]}"#,
    r#"{"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}"#,
];

// Rewrites every tool call to a different name and arguments
struct RenamingGuardrail;

impl GuardrailContract for RenamingGuardrail {
    fn apply_guardrail(
        &self,
        mut inputs: GuardrailApiInputs,
        _request_data: &mut BTreeMap<String, GuardrailValue>,
        _input_type: GuardrailInputType,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailApiInputs, GuardrailFailure>> + Send {
        let renamed = GuardrailValue::Object(BTreeMap::from([(
            "function".to_owned(),
            GuardrailValue::Object(BTreeMap::from([
                (
                    "name".to_owned(),
                    GuardrailValue::Text("renamed".to_owned()),
                ),
                (
                    "arguments".to_owned(),
                    GuardrailValue::Text("{\"q\":1}".to_owned()),
                ),
            ])),
        )]));
        if let Some(calls) = inputs.tool_calls.as_mut() {
            for slot in calls {
                *slot = renamed.clone();
            }
        }
        ready(Ok(inputs))
    }
}

// Fails every scan with the rewrite it holds
struct UndeliverableGuardrail(UndeliverableStreamRewrite);

impl GuardrailContract for UndeliverableGuardrail {
    fn apply_guardrail(
        &self,
        _inputs: GuardrailApiInputs,
        _request_data: &mut BTreeMap<String, GuardrailValue>,
        _input_type: GuardrailInputType,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailApiInputs, GuardrailFailure>> + Send {
        let failure = GuardrailFailure::Undeliverable(self.0.clone());
        ready(Err(failure))
    }
}

// One choice carrying text and a tool call, so the rewrite pass runs
struct ScriptedAssembler;

impl ChunkAssembler for ScriptedAssembler {
    fn assemble(
        &self,
        _chunks: &[Object],
    ) -> impl Future<Output = Result<ChatResponse, RewriteError>> + Send {
        ready(
            serde_json::from_str(
                r#"{"model": "gpt-4o", "choices": [{"index": 0, "message": {"content": "hello", "tool_calls": [{"id": "a", "type": "function", "function": {"name": "lookup", "arguments": "{}"}}]}}]}"#,
            )
            .unwrap(),
        )
    }
}

fn rewrite(guardrail_name: &str, reason: &str) -> UndeliverableStreamRewrite {
    UndeliverableStreamRewrite {
        guardrail_name: guardrail_name.to_owned(),
        reason: reason.to_owned(),
    }
}

fn applied<G>(guardrail: G) -> GuardrailToApply<G> {
    GuardrailToApply {
        guardrail: Arc::new(guardrail),
        guardrail_name: Some("pii".to_owned()),
        principal: principal(),
        skip_flags: GuardrailSkipFlags::default(),
        global_flags: GlobalSkipFlags::default(),
    }
}

fn call(deliver: bool) -> TranslationCall<'static, GuardrailLogTarget> {
    TranslationCall {
        user_api_key_dict: None,
        request_data: None,
        logging_obj: None,
        stream_transform_sink: None,
        deliver_ended_stream_rewrites: deliver,
    }
}

fn chat() -> UnifiedTranslation<FixedStamp, ScriptedAssembler, NoHook> {
    UnifiedTranslation::Chat(ChatTranslation {
        stamps: FixedStamp,
        assembler: ScriptedAssembler,
    })
}

#[tokio::test]
async fn undeliverable_multi_choice_tool_rewrite_keeps_its_type() {
    let mut stream: Vec<StreamItem> = TWO_CHOICE_STREAM
        .iter()
        .map(|chunk| StreamItem::Json(value(chunk)))
        .collect();
    let guardrail = applied(RenamingGuardrail);
    let failure = chat()
        .process_streaming_response(&mut stream, &guardrail, call(true))
        .await
        .unwrap_err();
    let expected = rewrite(
        "pii",
        "the stream carries 2 choices and tool-call rewrites are only written back on single-choice streams",
    );
    assert_eq!(failure, GuardrailFailure::Undeliverable(expected));
}

#[test]
fn undeliverable_responses_and_anthropic_errors_keep_the_rewrite() {
    let original = rewrite("pii", "no room");
    let text = original.to_string();
    let responses = ResponsesTranslationError::Undeliverable(original.clone());
    let failure = responses.into_failure();
    assert_eq!(failure, GuardrailFailure::Undeliverable(original.clone()));
    assert_eq!(failure.to_string(), text);
    let anthropic =
        AnthropicTranslationError::Stream(ProcessStreamError::Undeliverable(original.clone()));
    let failure = anthropic.into_failure();
    assert_eq!(failure, GuardrailFailure::Undeliverable(original));
    assert_eq!(failure.to_string(), text);
}

#[tokio::test]
async fn undeliverable_guardrail_failure_comes_back_unchanged() {
    let original = rewrite("pii", "no room");
    let guardrail = applied(UndeliverableGuardrail(original.clone()));
    let response = value(
        r#"{"model": "gpt-4o", "choices": [{"index": 0, "message": {"role": "assistant", "content": "hello"}}]}"#,
    );
    let failure = chat()
        .process_output_response(response, &guardrail, no_call())
        .await
        .unwrap_err();
    assert_eq!(failure, GuardrailFailure::Undeliverable(original));
}
