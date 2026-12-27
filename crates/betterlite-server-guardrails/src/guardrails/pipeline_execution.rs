use std::sync::Arc;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::pipeline::json_value::JsonValue as PolicyJsonValue;
use betterlite_policy::pipeline::{GuardrailPipeline, PipelineMode};

use crate::guardrail_dispatch::ports::CallerToolCalls;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::hook_execution::execute::HookExecution;
use crate::guardrails::pipeline_execution::result::{
    PipelineResultContext, handle_pipeline_result,
};
use crate::guardrails::pipeline_executor::executor::translation::NoEndpointTranslation;
use crate::guardrails::pipeline_executor::executor::{ExecuteSteps, PipelineExecutor};
use crate::guardrails::pipeline_slots::slots::policy_pipelines;

pub mod result;

mod tests;

// Everything one maybe_execute_pipelines call gives the pipelines it runs
pub struct PipelineCall<'call> {
    pub data: &'call mut JsonMap,
    pub key: &'call UserAPIKeyAuth,
    pub call_type: HookCallType,
    pub event_hook: PipelineMode,
    pub raw_snapshot: Option<&'call JsonMap>,
    pub response: Option<&'call JsonValue>,
    pub callbacks: &'call [Arc<dyn ProxyCallback>],
}

// B3247's executor and B8392's hook execution; B8399 builds the real one from the proxy's parts
pub struct PipelineExecution {
    pub executor: Arc<PipelineExecutor>,
    pub hooks: Arc<HookExecution>,
    // B10604's one tool-call store, read through the view of the key the call authenticated
    pub tool_calls: Arc<dyn CallerToolCalls>,
}

// LiteLLM passes data itself as the step input while there is no response, and a copy carrying it otherwise
struct PipelineRun<'run> {
    pipeline: &'run GuardrailPipeline,
    policy_name: &'run str,
    data: &'run mut JsonMap,
    current: Option<&'run JsonValue>,
    principal: &'run Principal,
    tool_calls: &'run Arc<DualLocalCache>,
    call_type: &'run str,
    snapshot: Option<&'run RequestData>,
    hooks: &'run HookExecution,
    callbacks: &'run [Arc<dyn ProxyCallback>],
}

impl PipelineExecution {
    // LiteLLM's ProxyLogging._maybe_execute_pipelines
    pub async fn maybe_execute_pipelines(
        &self,
        call: PipelineCall<'_>,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        let pipelines = policy_pipelines(call.data);
        if pipelines.is_empty() {
            return Ok(None);
        }
        let call_type_text = call.call_type.name();
        let principal = request_principal(call.key);
        let tool_calls = self.tool_calls.for_key(Some(call.key));
        let snapshot = call.raw_snapshot.map(to_request_data).transpose()?;
        let original = call.response;
        let mut current = original.cloned();
        for (policy_name, pipeline) in pipelines {
            if pipeline.mode != call.event_hook {
                continue;
            }
            let run = PipelineRun {
                pipeline: &pipeline,
                policy_name: &policy_name,
                data: &mut *call.data,
                current: current.as_ref(),
                principal: &principal,
                tool_calls: &tool_calls,
                call_type: call_type_text,
                snapshot: snapshot.as_ref(),
                hooks: self.hooks.as_ref(),
                callbacks: call.callbacks,
            };
            current = self.run_pipeline(run).await?;
        }
        Ok(current.filter(|value| original != Some(value)))
    }

    // One pipeline: its steps run on the step input, then B3240's result goes to the result handler
    async fn run_pipeline(
        &self,
        run: PipelineRun<'_>,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        let PipelineRun {
            pipeline,
            policy_name,
            data,
            current,
            principal,
            tool_calls,
            call_type,
            snapshot,
            hooks,
            callbacks,
        } = run;
        let mut payload = step_input(data, current)?;
        let result = self
            .executor
            .execute_steps::<NoEndpointTranslation>(ExecuteSteps {
                steps: &pipeline.steps,
                mode: pipeline.mode,
                data: &mut payload,
                user_api_key_dict: principal,
                tool_calls,
                call_type,
                policy_name,
                raw_request_snapshot: snapshot,
                streaming_chunks: None,
                endpoint_translation: None,
            })
            .await
            .map_err(|error| ProxyHookError::Other(error.to_string()))?;
        let next = next_response(current, result.modified_data.as_ref())?;
        handle_pipeline_result(
            &PipelineResultContext { hooks, callbacks },
            &result,
            data,
            policy_name,
            current,
        )?;
        Ok(next)
    }
}

// The authenticated key as B732's principal, the way the identity seam projects any key
pub(crate) fn request_principal(key: &UserAPIKeyAuth) -> Principal {
    principal_from_key(
        key,
        Projection {
            auth_method: AuthMethod::ApiKey,
            issuer: None,
            subject_fallback: None,
            scopes: &[],
            credential_ref: None,
            network: None,
        },
    )
}

// LiteLLM hands B3247 the shallow copy {**data, "response": current_response} when there is one
fn step_input(data: &JsonMap, response: Option<&JsonValue>) -> Result<RequestData, ProxyHookError> {
    let mut copy = data.clone();
    if let Some(current) = response {
        copy.insert("response".to_owned(), current.clone());
    }
    to_request_data(&copy)
}

// The bridge's path from provider JSON to B3247's values, so a number keeps its text
fn to_request_data(data: &JsonMap) -> Result<RequestData, ProxyHookError> {
    serde_json::from_value::<OpaqueParams>(JsonValue::Object(data.clone()))
        .map(|params| params.0)
        .map_err(|error| ProxyHookError::Other(error.to_string()))
}

// result.modified_data["response"] when there is a current response, with a JSON null reading as none
fn next_response(
    current: Option<&JsonValue>,
    modified: Option<&PolicyJsonValue>,
) -> Result<Option<JsonValue>, ProxyHookError> {
    let Some(chained) = current else {
        return Ok(None);
    };
    let Some(PolicyJsonValue::Object(fields)) = modified else {
        return Ok(Some(chained.clone()));
    };
    let Some(value) = fields.get("response") else {
        return Ok(Some(chained.clone()));
    };
    match value {
        PolicyJsonValue::Null => Ok(None),
        other @ (PolicyJsonValue::Bool(_)
        | PolicyJsonValue::Number(_)
        | PolicyJsonValue::String(_)
        | PolicyJsonValue::Array(_)
        | PolicyJsonValue::Object(_)) => {
            let converted = serde_json::to_value(other)
                .map_err(|error| ProxyHookError::Other(error.to_string()))?;
            Ok(Some(converted))
        }
    }
}
