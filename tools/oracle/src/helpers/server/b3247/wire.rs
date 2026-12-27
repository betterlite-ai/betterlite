use std::collections::BTreeMap;
use std::future::ready;
use std::sync::Arc;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_policy::pipeline::{PipelineMode, PipelineStep};
use betterlite_server_guardrails::guardrails::pipeline_executor::executor::translation::NoEndpointTranslation;
use betterlite_server_guardrails::guardrails::pipeline_executor::executor::{
    ExecuteSteps, PipelineExecutor,
};
use betterlite_server_guardrails::guardrails::pipeline_executor::hooks::{
    HookFuture, PipelineUnifiedHooks, RegisteredEntry, RegisteredGuardrails, StepGuardrail,
};
use betterlite_server_guardrails::guardrails::unified_guardrail::hooks::{
    CallResponse, GuardrailToRun, HookRequest, InputCall,
};
use serde_json::Value;
use tokio::runtime::Builder;

use super::scripting::{GuardrailDocument, ScriptedHooks, scripted};

const CALLER: &str = r#"{"principal_type":"human","subject":"sub","auth_method":"api_key"}"#;

struct NoUnifiedHooks;

impl PipelineUnifiedHooks for NoUnifiedHooks {
    fn run_pre_call<'scope, 'call>(
        &'scope self,
        _call: InputCall<'call, StepGuardrail<'call>>,
    ) -> HookFuture<'call, Result<(), GuardrailFailure>>
    where
        'scope: 'call,
    {
        Box::pin(ready(Err(GuardrailFailure::Other(
            "unified pre-call hooks are not scripted".to_owned(),
        ))))
    }

    fn run_post_call_success<'scope, 'call>(
        &'scope self,
        _guardrail: Option<&'call GuardrailToRun<StepGuardrail<'call>>>,
        _request: HookRequest<'call>,
        _response: CallResponse,
    ) -> HookFuture<'call, Result<Option<GuardrailValue>, GuardrailFailure>>
    where
        'scope: 'call,
    {
        tracing::warn!("the oracle does not script the unified post-call hook");
        let refusal =
            GuardrailFailure::Other("unified post-call hooks are not scripted".to_owned());
        Box::pin(ready(Err(refusal)))
    }
}

fn record_applied(data: &mut RequestData, guardrail_name: &str) {
    data.insert(
        "applied".to_owned(),
        GuardrailValue::Text(guardrail_name.to_owned()),
    );
}

fn executor(documents: &[GuardrailDocument]) -> Result<PipelineExecutor, Box<HelperError>> {
    let mut entries = Vec::new();
    let mut pre_scripts = BTreeMap::new();
    let mut post_scripts = BTreeMap::new();
    for document in documents {
        entries.push(RegisteredEntry(Arc::new(scripted(document)?)));
        pre_scripts.insert(document.name.clone(), document.pre.clone());
        post_scripts.insert(document.name.clone(), document.post.clone());
    }
    Ok(PipelineExecutor {
        lookup: Arc::new(RegisteredGuardrails(entries)),
        unified: Arc::new(NoUnifiedHooks),
        own_hooks: Arc::new(ScriptedHooks {
            pre: pre_scripts,
            post: post_scripts,
        }),
        pre_call_token: PreCallToken("b3247".to_owned()),
        record_applied,
    })
}

pub(super) fn run_execute_steps(
    mode: PipelineMode,
    steps: &[PipelineStep],
    data: &RequestData,
    documents: &[GuardrailDocument],
) -> HelperResult {
    let pipeline_executor = executor(documents)?;
    let caller: Principal = serde_json::from_str(CALLER).or_value_error()?;
    let tool_calls = Arc::new(DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).or_value_error()?);
    let runtime = Builder::new_current_thread().build().or_config_error()?;
    let mut request = data.clone();
    let result = runtime
        .block_on(
            pipeline_executor.execute_steps::<NoEndpointTranslation>(ExecuteSteps {
                steps,
                mode,
                data: &mut request,
                user_api_key_dict: &caller,
                tool_calls: &tool_calls,
                call_type: "completion",
                policy_name: "test-pipeline",
                raw_request_snapshot: None,
                streaming_chunks: None,
                endpoint_translation: None,
            }),
        )
        .or_value_error()?;
    let mut value = serde_json::to_value(&result).or_value_error()?;
    strip_durations(&mut value);
    Ok(value)
}

fn strip_durations(value: &mut Value) {
    let Value::Object(fields) = value else {
        return;
    };
    let Some(Value::Array(results)) = fields.get_mut("step_results") else {
        return;
    };
    for result in results {
        if let Value::Object(step) = result {
            drop(step.remove("duration_seconds"));
        }
    }
}
