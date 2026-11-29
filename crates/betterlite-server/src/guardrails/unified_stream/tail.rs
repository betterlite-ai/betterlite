use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::guardrail_translation::{BaseTranslation, GuardrailToApply};
use betterlite_guardrails::unified_dispatch::stream_items::trailing_metadata_chunks;

use super::error::RoundFailure;
use super::round::{self, TransformState};
use super::{StreamBuffers, StreamLoopParams, StreamOutput};

// LiteLLM's _emit_stream_tail: flush the held text with holdback 0, then replay metadata chunks
pub(crate) async fn emit_stream_tail<T, G, E>(
    params: &mut StreamLoopParams<'_, T, GuardrailToApply<G>>,
    state: &mut TransformState,
    buffers: StreamBuffers<'_>,
    last_chunk: Option<&GuardrailValue>,
) -> Result<(), RoundFailure<E>>
where
    T: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync,
    G: GuardrailContract + Send + Sync,
{
    let StreamBuffers {
        responses_so_far,
        responses_yielded,
        outputs,
    } = buffers;
    if let Some(reference_chunk) = last_chunk {
        round::emit_transform_round(
            params,
            state,
            StreamBuffers {
                responses_so_far: &mut *responses_so_far,
                responses_yielded: &mut *responses_yielded,
                outputs: &mut *outputs,
            },
            reference_chunk,
            true,
        )
        .await?;
    }
    let json_values: Vec<GuardrailValue> = responses_so_far
        .iter()
        .filter_map(|item| match item {
            StreamItem::Json(value) => Some(value.clone()),
            StreamItem::Bytes(_) => None,
        })
        .collect();
    for trailing in trailing_metadata_chunks(&json_values) {
        let chunk = StreamItem::Json(trailing.clone());
        responses_yielded.push(chunk.clone());
        outputs.push_back(StreamOutput::Item(chunk));
    }
    Ok(())
}

mod tests;
