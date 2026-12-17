use std::collections::BTreeSet;
use std::future::Future;

use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::pipeline::{PipelineAction, PipelineExecutionResult};
use betterlite_policy::response_retrieval::PolicyPipelines;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;

use super::error::StreamDataError;
use super::marker::RouteMarker;
use super::stops::{handled_result, pipeline_stop};
use super::{StreamGuardrails, request_route};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::pipeline_execution::result::PipelineResultContext;
use crate::guardrails::pipeline_executor::error::PipelineExecError;
use crate::guardrails::pipeline_executor::executor::ExecuteSteps;
use crate::guardrails::pipeline_executor::step::PipelineTranslation;
use crate::guardrails::pipeline_slots::model_guardrails::{
    DeploymentGuardrails, merge_model_level_guardrails,
};
use crate::guardrails::pipeline_slots::slots::step_guardrail_names;
use crate::guardrails::pipeline_slots::streaming::streamable_post_call_pipelines;
use crate::guardrails::post_call_hooks::chunk::StreamTranslation;
use crate::guardrails::proxy_stream_wrapper::env::{PipelineRunner, PipelineSource, PipelineStop};
use crate::guardrails::proxy_stream_wrapper::error::StreamWrapError;

const MISSING_PARTS: &str =
    "the streaming guardrail pipelines cannot run before the stream parts are installed";

impl PipelineSource for StreamGuardrails {
    fn streamable_post_call_pipelines(
        &self,
        request_data: &RequestData,
        user_api_key_dict: &UserApiKey,
    ) -> PolicyPipelines {
        let Some(parts) = &self.parts else {
            return Vec::new();
        };
        let data: JsonMap = match convert(request_data) {
            Ok(fields) => fields,
            Err(error) => {
                tracing::error!(%error, "the stream's request data did not convert, so no pipeline gates the stream");
                return Vec::new();
            }
        };
        let route = request_route(user_api_key_dict);
        let callbacks = parts.pipeline_callbacks.as_ref();
        match parts.translations.route_translation(route) {
            StreamTranslation::Absent => {
                streamable_post_call_pipelines(&data, None::<&RouteMarker<false>>, route, callbacks)
            }
            StreamTranslation::Present { assembles: true } => {
                streamable_post_call_pipelines(&data, Some(&RouteMarker::<true>), route, callbacks)
            }
            StreamTranslation::Present { assembles: false } => {
                streamable_post_call_pipelines(&data, Some(&RouteMarker::<false>), route, callbacks)
            }
        }
    }

    // LiteLLM's _pipeline_step_guardrail_names over the streamable pipelines, the set stream_gated_guardrail_names answers
    fn gated_names(&self, pipelines: &PolicyPipelines) -> BTreeSet<String> {
        step_guardrail_names(pipelines)
    }

    // LiteLLM's _check_and_merge_model_level_guardrails, which returns the data unchanged without a router
    fn merge_model_level_guardrails(&self, request_data: &mut RequestData) {
        let Some(finder) = self
            .parts
            .as_ref()
            .and_then(|parts| parts.deployments.as_deref())
        else {
            return;
        };
        match merged_request(request_data, finder) {
            Ok(merged) => *request_data = merged,
            Err(error) => {
                tracing::error!(%error, "the model-level guardrails were not merged into the stream's request data");
            }
        }
    }

    fn handle_pipeline_result(
        &self,
        result: PipelineExecutionResult,
        request_data: &mut RequestData,
        policy_name: &str,
        original_response: &[StreamItem],
    ) -> Option<PipelineStop> {
        let Some(parts) = &self.parts else {
            let missing = ProxyHookError::Other(MISSING_PARTS.to_owned());
            return Some(PipelineStop::Error(StreamWrapError::from(missing)));
        };
        let context = PipelineResultContext {
            hooks: parts.pipelines.hooks.as_ref(),
            callbacks: &self.callbacks,
        };
        handled_result(
            &context,
            &result,
            request_data,
            policy_name,
            original_response,
        )
        .err()
        .map(|error| pipeline_stop(error, request_data))
    }
}

impl<T> PipelineRunner<T> for StreamGuardrails
where
    T: PipelineTranslation,
{
    fn execute_steps<'call>(
        &'call self,
        request: ExecuteSteps<'call, T>,
    ) -> impl Future<Output = Result<PipelineExecutionResult, PipelineExecError>> + Send + 'call
    {
        async move {
            let Some(parts) = &self.parts else {
                // the source answers no pipelines without parts, and the result handler then stops the stream
                return Ok(PipelineExecutionResult {
                    terminal_action: PipelineAction::Block,
                    step_results: Vec::new(),
                    modified_data: None,
                    error_message: Some(MISSING_PARTS.to_owned()),
                    modify_response_message: None,
                    original_exception: None,
                });
            };
            parts.pipelines.executor.execute_steps(request).await
        }
    }
}

fn merged_request(
    request_data: &RequestData,
    deployments: &(dyn DeploymentGuardrails + Send + Sync),
) -> Result<RequestData, StreamDataError> {
    let data: JsonMap = convert(request_data)?;
    let finder: &dyn DeploymentGuardrails = deployments;
    let merged = merge_model_level_guardrails(&data, Some(finder), true, None)?;
    Ok(convert::<_, OpaqueParams>(&merged)?.0)
}
