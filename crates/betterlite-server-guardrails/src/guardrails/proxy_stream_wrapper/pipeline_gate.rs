use std::mem;
use std::sync::Arc;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_core::routes::CallType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::stream_chunk_events::stream_item_value;
use betterlite_guardrails::unified_dispatch::emit::{
    StreamErrorEmission, emit_streaming_http_error, handle_streaming_block,
};
use betterlite_policy::pipeline::PipelineMode;
use betterlite_policy::response_retrieval::PolicyPipelines;
use futures_util::StreamExt as _;

use crate::failure_hook::lift::call_type_name;
use crate::guardrails::pipeline_executor::executor::ExecuteSteps;
use crate::guardrails::pipeline_executor::step::PipelineTranslation;
use crate::guardrails::proxy_stream_wrapper::env::{
    ItemStream, PipelineRunner, PipelineSource, PipelineStop, SharedRequestData, StageRequestData,
};
use crate::guardrails::proxy_stream_wrapper::error::StreamWrapError;

// What the gate sends once the pipelines answered
pub enum GateOutcome {
    Yield(Vec<StreamItem>),
    Fail(StreamWrapError),
}

// Everything the gate reads besides the buffered stream; one value keeps the call under the argument limit
pub struct GateParams<'gate, T, R>
where
    T: PipelineTranslation,
    R: PipelineRunner<T>,
{
    pub source: &'gate dyn PipelineSource,
    pub pipelines: PolicyPipelines,
    pub principal: &'gate Principal,
    pub tool_calls: &'gate Arc<DualLocalCache>,
    pub call_type: CallType,
    pub translation: &'gate T,
    pub shared: SharedRequestData,
    pub runner: &'gate R,
}

// _pipeline_gated_stream: buffer the whole stream, run every post_call pipeline over it, then release or stop
#[must_use]
pub fn gate_with_pipelines<'stream, T, R>(
    mut source: ItemStream<'stream>,
    params: GateParams<'stream, T, R>,
) -> ItemStream<'stream>
where
    T: PipelineTranslation + 'stream,
    R: PipelineRunner<T> + 'stream,
{
    Box::pin(async_stream::stream! {
        let mut buffered: Vec<StreamItem> = Vec::new();
        while let Some(next) = source.next().await {
            match next {
                Ok(item) => buffered.push(item),
                Err(error) => {
                    yield Err(error);
                    return;
                }
            }
        }
        if buffered.is_empty() {
            return;
        }
        match run_pipelines(&params, &mut buffered).await {
            GateOutcome::Yield(items) => {
                for item in items {
                    yield Ok(item);
                }
            }
            GateOutcome::Fail(error) => yield Err(error),
        }
    })
}

async fn run_pipelines<T, R>(
    params: &GateParams<'_, T, R>,
    buffered: &mut Vec<StreamItem>,
) -> GateOutcome
where
    T: PipelineTranslation,
    R: PipelineRunner<T>,
{
    let mut data = StageRequestData::new(&params.shared);
    let call_type_text = call_type_name(params.call_type).unwrap_or_default();
    for (policy_name, pipeline) in &params.pipelines {
        let request = ExecuteSteps {
            steps: pipeline.steps.as_slice(),
            mode: PipelineMode::PostCall,
            data: &mut data.current,
            user_api_key_dict: params.principal,
            tool_calls: params.tool_calls,
            call_type: call_type_text.as_str(),
            policy_name: policy_name.as_str(),
            raw_request_snapshot: None,
            streaming_chunks: Some(&mut *buffered),
            endpoint_translation: Some(params.translation),
        };
        let result = match params.runner.execute_steps(request).await {
            Ok(result) => result,
            Err(error) => return GateOutcome::Fail(StreamWrapError::from(error)),
        };
        let stopped = params.source.handle_pipeline_result(
            result,
            &mut data.current,
            policy_name.as_str(),
            buffered.as_slice(),
        );
        if let Some(stop) = stopped {
            return stop_outcome(
                stop,
                params.translation,
                params.call_type,
                buffered.as_slice(),
                &data.current,
            );
        }
    }
    GateOutcome::Yield(mem::take(buffered))
}

fn stop_outcome<T>(
    stop: PipelineStop,
    translation: &T,
    call_type: CallType,
    buffered: &[StreamItem],
    request_data: &RequestData,
) -> GateOutcome
where
    T: PipelineTranslation,
{
    match stop {
        PipelineStop::ModifyResponse(mut failure) => {
            if failure.original_response.is_none() {
                failure.original_response = Some(GuardrailValue::Array(
                    buffered.iter().map(stream_item_value).collect(),
                ));
            }
            match handle_streaming_block(
                translation,
                GuardrailFailure::ModifyResponse(failure),
                false,
                &[],
            ) {
                Ok(frames) => {
                    GateOutcome::Yield(frames.into_iter().map(StreamItem::Bytes).collect())
                }
                Err(error) => GateOutcome::Fail(StreamWrapError::from(error)),
            }
        }
        PipelineStop::Http(error) => {
            let emission = StreamErrorEmission {
                call_type: Some(call_type),
                responses_so_far: buffered,
                request_data,
                translation: Some(translation),
                stream_started: false,
                responses_yielded: None,
            };
            match emit_streaming_http_error(error, &emission) {
                Ok(items) => GateOutcome::Yield(items),
                Err(emission_error) => GateOutcome::Fail(StreamWrapError::from(emission_error)),
            }
        }
        PipelineStop::Error(error) => GateOutcome::Fail(error),
    }
}
