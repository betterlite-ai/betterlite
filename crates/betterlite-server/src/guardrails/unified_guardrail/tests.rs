#![cfg(test)]

pub(crate) mod support;

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::failure::UndeliverableStreamRewrite;
use betterlite_core::guardrails::streaming_rewrite::traits::{
    ApplySurface, HookSurface, NamedGuardrail, PostCallHook, PostCallSurface, UserApiKey,
};
use betterlite_core::routes::CallType;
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
use betterlite_guardrails::streaming_rewrite::callback::StepCallback;
use betterlite_guardrails::streaming_rewrite::step::{
    StepOutcome, StreamingStep, run_streaming_step,
};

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
    DeliveringTranslation, FixedStamp, NoHook, no_call, principal, registry_with_assembler, value,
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
#[derive(Clone)]
struct ScriptedAssembler;

impl ChunkAssembler for ScriptedAssembler {
    fn assemble(
        &self,
        _chunks: &[Object],
    ) -> impl Future<Output = Result<ChatResponse, RewriteError>> + Send {
        ready(Ok(serde_json::from_str(
            r#"{"model": "gpt-4o", "choices": [{"index": 0, "message": {"content": "hello", "tool_calls": [{"id": "a", "type": "function", "function": {"name": "lookup", "arguments": "{}"}}]}}]}"#,
        )
        .unwrap()))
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
    let anthropic_failure = anthropic.into_failure();
    assert_eq!(anthropic_failure, GuardrailFailure::Undeliverable(original));
    assert_eq!(anthropic_failure.to_string(), text);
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

const SINGLE_CHOICE_STREAM: [&str; 3] = [
    r#"{"choices": [{"index": 0, "delta": {"content": "hel"}}]}"#,
    r#"{"choices": [{"index": 0, "delta": {"content": "lo"}}]}"#,
    r#"{"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}"#,
];

fn chat_stream(chunks: &[&str]) -> Vec<StreamItem> {
    chunks
        .iter()
        .map(|chunk| StreamItem::Json(value(chunk)))
        .collect()
}

fn record_applied(request_data: &mut BTreeMap<String, GuardrailValue>, guardrail_name: &str) {
    request_data.insert(
        "applied".to_owned(),
        GuardrailValue::Array(vec![GuardrailValue::Text(guardrail_name.to_owned())]),
    );
}

#[derive(Clone, Copy)]
enum Rewrite {
    Text,
    ToolArguments,
}

struct PipelineCallback {
    rewrite: Rewrite,
}

impl NamedGuardrail for PipelineCallback {
    fn guardrail_name(&self) -> Option<&str> {
        Some("pii")
    }
}

impl GuardrailContract for PipelineCallback {
    fn apply_guardrail(
        &self,
        mut inputs: GuardrailApiInputs,
        _request_data: &mut BTreeMap<String, GuardrailValue>,
        _input_type: GuardrailInputType,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailApiInputs, GuardrailFailure>> + Send {
        match self.rewrite {
            Rewrite::Text => {
                inputs.texts = inputs.texts.map(|texts| {
                    texts
                        .into_iter()
                        .map(|_text| String::from("rewritten"))
                        .collect()
                });
            }
            Rewrite::ToolArguments => {
                if let Some(calls) = inputs.tool_calls.as_mut() {
                    for slot in calls {
                        *slot = renamed_tool_call();
                    }
                }
            }
        }
        ready(Ok(inputs))
    }
}

impl StepCallback for PipelineCallback {
    fn hook_surface(&self) -> HookSurface {
        HookSurface {
            apply: ApplySurface {
                own_apply_guardrail: true,
                use_native_lifecycle_hooks: false,
            },
            post_call: PostCallSurface {
                own_success_hook: false,
                own_streaming_iterator_hook: false,
            },
        }
    }

    fn records_own_information(&self) -> bool {
        false
    }

    fn async_post_call_success_hook(
        &self,
        _call: PostCallHook<'_>,
    ) -> impl Future<Output = Result<Option<GuardrailValue>, GuardrailFailure>> + Send {
        ready(Ok(None))
    }
}

struct LegacyHookCallback;

impl NamedGuardrail for LegacyHookCallback {
    fn guardrail_name(&self) -> Option<&str> {
        Some("pii")
    }
}

impl GuardrailContract for LegacyHookCallback {
    fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        _request_data: &mut BTreeMap<String, GuardrailValue>,
        _input_type: GuardrailInputType,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailApiInputs, GuardrailFailure>> + Send {
        ready(Ok(inputs))
    }
}

impl StepCallback for LegacyHookCallback {
    fn hook_surface(&self) -> HookSurface {
        HookSurface {
            apply: ApplySurface {
                own_apply_guardrail: false,
                use_native_lifecycle_hooks: false,
            },
            post_call: PostCallSurface {
                own_success_hook: true,
                own_streaming_iterator_hook: false,
            },
        }
    }

    fn records_own_information(&self) -> bool {
        false
    }

    fn async_post_call_success_hook(
        &self,
        call: PostCallHook<'_>,
    ) -> impl Future<Output = Result<Option<GuardrailValue>, GuardrailFailure>> + Send {
        if let Some(response) = call.response.as_mut() {
            replace_message_text(response, "hooked");
        }
        ready(Ok(None))
    }
}

fn replace_message_text(response: &mut GuardrailValue, text: &str) {
    let GuardrailValue::Object(fields) = response else {
        return;
    };
    let Some(GuardrailValue::Array(choices)) = fields.get_mut("choices") else {
        return;
    };
    for choice in choices {
        let GuardrailValue::Object(choice) = choice else {
            continue;
        };
        let Some(GuardrailValue::Object(message)) = choice.get_mut("message") else {
            continue;
        };
        message.insert("content".to_owned(), GuardrailValue::Text(text.to_owned()));
    }
}

fn renamed_tool_call() -> GuardrailValue {
    GuardrailValue::Object(BTreeMap::from([(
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
    )]))
}

#[tokio::test]
async fn pipeline_step_applies_a_unified_text_rewrite() {
    let built = registry_with_assembler(ScriptedAssembler);
    let entry = built.get(CallType::Acompletion).unwrap();
    let translation = DeliveringTranslation {
        inner: &entry.translation,
    };
    let guardrail = PipelineCallback {
        rewrite: Rewrite::Text,
    };
    let mut stream = chat_stream(&SINGLE_CHOICE_STREAM);
    let mut hook_input = BTreeMap::new();
    let user = UserApiKey::new();
    let caller = principal();
    let step = StreamingStep {
        guardrail: "pii",
        streaming_chunks: &mut stream,
        hook_input: &mut hook_input,
        user_api_key_dict: &user,
        principal: &caller,
        logging_obj: None,
    };
    let outcome = run_streaming_step(&guardrail, &translation, step, record_applied)
        .await
        .unwrap();
    assert_eq!(outcome, StepOutcome::Applied);
    let expected = chat_stream(&[
        r#"{"choices": [{"index": 0, "delta": {"content": "rewritten"}}]}"#,
        r#"{"choices": [{"index": 0, "delta": {"content": ""}}]}"#,
        SINGLE_CHOICE_STREAM[2],
    ]);
    assert_eq!(stream, expected);
    assert_eq!(
        hook_input.get("applied"),
        Some(&GuardrailValue::Array(vec![GuardrailValue::Text(
            "pii".to_owned()
        )]))
    );
}

#[tokio::test]
async fn pipeline_step_delivers_a_legacy_hook_rewrite() {
    let built = registry_with_assembler(ScriptedAssembler);
    let entry = built.get(CallType::Acompletion).unwrap();
    let translation = DeliveringTranslation {
        inner: &entry.translation,
    };
    let guardrail = LegacyHookCallback;
    let mut stream = chat_stream(&SINGLE_CHOICE_STREAM);
    let mut hook_input = BTreeMap::new();
    let user = UserApiKey::new();
    let caller = principal();
    let step = StreamingStep {
        guardrail: "pii",
        streaming_chunks: &mut stream,
        hook_input: &mut hook_input,
        user_api_key_dict: &user,
        principal: &caller,
        logging_obj: None,
    };
    let outcome = run_streaming_step(&guardrail, &translation, step, record_applied)
        .await
        .unwrap();
    assert_eq!(outcome, StepOutcome::Applied);
    let expected = chat_stream(&[
        r#"{"choices": [{"index": 0, "delta": {"content": "hooked"}}]}"#,
        r#"{"choices": [{"index": 0, "delta": {"content": ""}}]}"#,
        SINGLE_CHOICE_STREAM[2],
    ]);
    assert_eq!(stream, expected);
    assert_eq!(
        hook_input.get("applied"),
        Some(&GuardrailValue::Array(vec![GuardrailValue::Text(
            "pii".to_owned()
        )]))
    );
}

#[tokio::test]
async fn pipeline_step_discards_a_two_choice_tool_rewrite() {
    let built = registry_with_assembler(ScriptedAssembler);
    let entry = built.get(CallType::Acompletion).unwrap();
    let translation = DeliveringTranslation {
        inner: &entry.translation,
    };
    let guardrail = PipelineCallback {
        rewrite: Rewrite::ToolArguments,
    };
    let mut stream = chat_stream(&TWO_CHOICE_STREAM);
    let originals = chat_stream(&TWO_CHOICE_STREAM);
    let mut hook_input = BTreeMap::new();
    let user = UserApiKey::new();
    let caller = principal();
    let step = StreamingStep {
        guardrail: "pii",
        streaming_chunks: &mut stream,
        hook_input: &mut hook_input,
        user_api_key_dict: &user,
        principal: &caller,
        logging_obj: None,
    };
    let outcome = run_streaming_step(&guardrail, &translation, step, record_applied)
        .await
        .unwrap();
    let reason = "the stream carries 2 choices and tool-call rewrites are only written back on single-choice streams";
    assert_eq!(
        outcome,
        StepOutcome::Discarded {
            reason: reason.to_owned()
        }
    );
    assert_eq!(stream, originals);
    assert_eq!(hook_input.get("applied"), None);
}
