use std::collections::BTreeMap;
use std::future::{Future, ready};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_core::guardrails::streaming_rewrite::traits::{
    ApplySurface, HookSurface, NamedGuardrail, PostCallHook, PostCallSurface,
};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::stream_chunk_events::stream_item_value;
use betterlite_guardrails::guardrail_translation::{
    BaseTranslation, GuardrailToApply, TranslationCall,
};
use betterlite_guardrails::streaming_rewrite::callback::StepCallback;

use super::input::{GuardrailScript, HookMode, Kind, TranslationScript};

pub(super) struct Scripted<'script> {
    pub(super) script: &'script GuardrailScript,
}

impl NamedGuardrail for Scripted<'_> {
    fn guardrail_name(&self) -> Option<&str> {
        Some(&self.script.name)
    }
}

impl GuardrailContract for Scripted<'_> {
    fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        _request_data: &mut RequestData,
        _input_type: GuardrailInputType,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailApiInputs, GuardrailFailure>> + Send {
        ready(Ok(GuardrailApiInputs {
            texts: self.script.texts_out.clone().or(inputs.texts),
            images: inputs.images,
            tools: inputs.tools,
            tool_calls: self.script.tool_calls_out.clone().or(inputs.tool_calls),
            structured_messages: inputs.structured_messages,
            model: inputs.model,
            stream_holdback_chars: inputs.stream_holdback_chars,
        }))
    }
}

impl StepCallback for Scripted<'_> {
    fn hook_surface(&self) -> HookSurface {
        let unified = matches!(self.script.kind, Kind::Unified);
        HookSurface {
            apply: ApplySurface {
                own_apply_guardrail: unified,
                use_native_lifecycle_hooks: false,
            },
            post_call: PostCallSurface {
                own_success_hook: !unified,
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
        let response = self
            .script
            .hook
            .response
            .as_ref()
            .map(|scripted| assembled_value(&scripted.texts, &scripted.tool_calls));
        ready(Ok(match self.script.hook.mode {
            HookMode::Nothing => None,
            HookMode::Replace => response,
            HookMode::Mutate => {
                *call.response = response;
                None
            }
        }))
    }
}

fn assembled_value(texts: &[String], tool_calls: &[GuardrailValue]) -> GuardrailValue {
    let text_items = texts.iter().cloned().map(GuardrailValue::Text).collect();
    GuardrailValue::Object(BTreeMap::from([
        ("texts".to_owned(), GuardrailValue::Array(text_items)),
        (
            "tool_calls".to_owned(),
            GuardrailValue::Array(tool_calls.to_vec()),
        ),
    ]))
}

fn texts_of(items: &[GuardrailValue]) -> Vec<String> {
    let mut texts = Vec::with_capacity(items.len());
    for item in items {
        if let GuardrailValue::Text(text) = item {
            texts.push(text.clone());
        }
    }
    texts
}

fn scanned_inputs(response: &GuardrailValue) -> Option<GuardrailApiInputs> {
    let GuardrailValue::Object(fields) = response else {
        return None;
    };
    let Some(GuardrailValue::Array(texts)) = fields.get("texts") else {
        return None;
    };
    let Some(GuardrailValue::Array(tool_calls)) = fields.get("tool_calls") else {
        return None;
    };
    Some(GuardrailApiInputs {
        texts: Some(texts_of(texts)),
        images: None,
        tools: None,
        tool_calls: Some(tool_calls.clone()),
        structured_messages: None,
        model: None,
        stream_holdback_chars: None,
    })
}

fn write_text_rewrites(
    responses_so_far: &mut [StreamItem],
    rewritten: Option<Vec<String>>,
    text_count: usize,
) {
    let Some(matching_texts) = rewritten.filter(|changed| changed.len() == text_count) else {
        return;
    };
    let text_slots = responses_so_far
        .iter_mut()
        .filter(|item| matches!(item, StreamItem::Json(GuardrailValue::Text(_))));
    for (item, text) in text_slots.zip(matching_texts) {
        *item = StreamItem::Json(GuardrailValue::Text(text));
    }
}

pub(super) struct Translation<'script, const DELIVERS: bool> {
    pub(super) script: &'script TranslationScript,
}

impl<const DELIVERS: bool> BaseTranslation for Translation<'_, DELIVERS> {
    type LogTarget = GuardrailLogTarget;
    type Failure = GuardrailFailure;

    const DELIVERS_ENDED_STREAM_REWRITES: bool = DELIVERS;

    fn process_input_messages<G>(
        &self,
        _data: &mut BTreeMap<String, GuardrailValue>,
        _guardrail: &GuardrailToApply<G>,
        _logging_obj: Option<&mut Self::LogTarget>,
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        ready(Ok(()))
    }

    async fn process_output_response<G>(
        &self,
        response: GuardrailValue,
        guardrail: &GuardrailToApply<G>,
        call: TranslationCall<'_, Self::LogTarget>,
    ) -> Result<GuardrailValue, Self::Failure>
    where
        G: GuardrailContract + Send + Sync,
    {
        let Some(inputs) = scanned_inputs(&response).filter(|_| self.script.rescans) else {
            return Ok(response);
        };
        let mut request_data = RequestData::new();
        guardrail
            .apply_guardrail(
                inputs,
                &mut request_data,
                GuardrailInputType::Response,
                call.logging_obj,
            )
            .await?;
        Ok(response)
    }

    async fn process_streaming_response<G>(
        &self,
        responses_so_far: &mut Vec<StreamItem>,
        guardrail: &GuardrailToApply<G>,
        call: TranslationCall<'_, Self::LogTarget>,
    ) -> Result<(), Self::Failure>
    where
        G: GuardrailContract + Send + Sync,
    {
        let request_data = call.request_data.ok_or_else(|| {
            GuardrailFailure::Other("a streaming step always passes request_data".to_owned())
        })?;
        let logging_obj = call.logging_obj;
        let deliver_ended_stream_rewrites = call.deliver_ended_stream_rewrites;
        let values: Vec<GuardrailValue> = responses_so_far.iter().map(stream_item_value).collect();
        let texts = texts_of(&values);
        let text_count = texts.len();
        let tool_calls = self.script.tool_calls.clone();
        let stored_tools = tool_calls.clone().unwrap_or_default();
        let response = assembled_value(&texts, &stored_tools);
        request_data.insert("response".to_owned(), response);
        let inputs = GuardrailApiInputs {
            texts: Some(texts),
            images: None,
            tools: None,
            tool_calls,
            structured_messages: None,
            model: None,
            stream_holdback_chars: None,
        };
        let outputs = guardrail
            .apply_guardrail(
                inputs,
                request_data,
                GuardrailInputType::Response,
                logging_obj,
            )
            .await?;
        deliver_outputs(
            outputs,
            request_data,
            responses_so_far,
            text_count,
            deliver_ended_stream_rewrites,
        );
        Ok(())
    }
}

fn deliver_outputs(
    outputs: GuardrailApiInputs,
    request_data: &mut RequestData,
    responses_so_far: &mut [StreamItem],
    text_count: usize,
    deliver_rewrites: bool,
) {
    if deliver_rewrites {
        write_text_rewrites(responses_so_far, outputs.texts, text_count);
    }
    if let Some(delivered) = outputs.tool_calls {
        request_data.insert(
            "delivered_tool_calls".to_owned(),
            GuardrailValue::Array(delivered),
        );
    }
}
