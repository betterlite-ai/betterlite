use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Mutex, PoisonError};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::{
    ToolShape, count_change, rewrote, tool_call_shape,
};
use betterlite_core::guardrails::streaming_rewrite::traits::NamedGuardrail;

use crate::generic_guardrail_contracts::GuardrailInputType;
use crate::guardrail_base::contract::GuardrailContract;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};

#[derive(Debug, Clone, Copy, Default)]
pub struct Records {
    pub rewrote_texts: bool,
    pub rewrote_tool_calls: bool,
    pub tool_call_count_change: Option<(usize, usize)>,
}

// What one scan of a streamed response rewrote; LiteLLM's _StreamRewriteObserver
pub struct StreamRewriteObserver<'inner, Inner> {
    pub inner: &'inner Inner,
    pub records: Mutex<Records>,
}

#[must_use]
pub fn tool_shapes(inputs: &GuardrailApiInputs) -> Option<Vec<ToolShape>> {
    let calls = inputs.tool_calls.as_ref()?;
    let mut shapes = Vec::with_capacity(calls.len());
    for call in calls {
        shapes.push(tool_call_shape(call));
    }
    Some(shapes)
}

impl<Inner> StreamRewriteObserver<'_, Inner> {
    // A rewrite the stream cannot carry wins over one its endpoint does not write back.
    #[must_use]
    pub fn discard_reason(&self, deliver_rewrites: bool) -> Option<String> {
        let records = *self.records.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((sent, returned)) = records.tool_call_count_change {
            return Some(format!(
                "the guardrail returned {returned} tool calls for a stream that carried {sent}, and a rewrite that drops or adds a tool call cannot be written back"
            ));
        }
        if !deliver_rewrites && (records.rewrote_texts || records.rewrote_tool_calls) {
            return Some(
                "this endpoint's streaming pipeline does not write ended-stream rewrites back yet"
                    .to_owned(),
            );
        }
        None
    }
}

impl<Inner: NamedGuardrail> NamedGuardrail for StreamRewriteObserver<'_, Inner> {
    fn guardrail_name(&self) -> Option<&str> {
        self.inner.guardrail_name()
    }
}

impl<Inner: GuardrailContract> GuardrailContract for StreamRewriteObserver<'_, Inner> {
    fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        request_data: &mut BTreeMap<String, GuardrailValue>,
        input_type: GuardrailInputType,
        logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailApiInputs, GuardrailFailure>> + Send {
        async move {
            let sent_texts = inputs.texts.clone();
            let sent_shapes = tool_shapes(&inputs);
            let outputs = self
                .inner
                .apply_guardrail(inputs, request_data, input_type, logging_obj)
                .await?;
            let returned_shapes = tool_shapes(&outputs);
            {
                let mut records = self.records.lock().unwrap_or_else(PoisonError::into_inner);
                records.rewrote_texts = records.rewrote_texts
                    || rewrote(sent_texts.as_deref(), outputs.texts.as_deref());
                records.rewrote_tool_calls = records.rewrote_tool_calls
                    || rewrote(sent_shapes.as_deref(), returned_shapes.as_deref());
                records.tool_call_count_change = records
                    .tool_call_count_change
                    .or_else(|| count_change(sent_shapes.as_deref(), returned_shapes.as_deref()));
            }
            Ok(outputs)
        }
    }

    fn messages_cover_full_request(&self) -> bool {
        self.inner.messages_cover_full_request()
    }
}
