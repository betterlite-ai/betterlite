use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::sections::guardrail_judge::{EventHookParameter, JudgeParams};
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_records::record::GuardrailSpanSink;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::router_kind_error::RouterKindError;
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_guardrails::judge::apply::LLMAsAJudgeGuardrail;
use betterlite_guardrails::judge::config::{GuardrailEntry, LitellmParamsSource};
use betterlite_guardrails::judge::hooks::{
    GuardrailCallData, GuardrailEventHook, should_run_guardrail as judge_should_run,
};
use betterlite_guardrails::judge::initialize::initialize_guardrail;

use super::completion::RouterJudge;
use super::error::GuardCompletionError;
use super::judge_apply::judge_apply;
use crate::guardrail_dispatch::collected::Collected;
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::ports::ClassPorts;
use crate::guardrail_dispatch::vendor_hook::{HookFuture, VendorHook};
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};

pub(super) struct JudgeHook {
    pub(super) guard: Arc<LLMAsAJudgeGuardrail<GuardCompletionError>>,
    pub(super) base: GuardrailBase,
    pub(super) sink: Arc<dyn GuardrailSpanSink + Send + Sync>,
}

pub(in crate::guardrail_dispatch) fn build(
    ports: &ClassPorts,
    params: &LitellmParams,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let guardrail_name = base.settings.guardrail_name.as_deref();
    let Some(completion) = ports.completion.get() else {
        return Err(ClassBuildError::from(RouterKindError::EmptySlot {
            guardrail: guardrail_name.unwrap_or_default().to_owned(),
        }));
    };
    let judge_params = parsed_params(params).map_err(|source| RouterKindError::JudgeMode {
        guardrail: guardrail_name.unwrap_or_default().to_owned(),
        source,
    })?;
    let entry = GuardrailEntry {
        guardrail_name,
        litellm_params: Some(LitellmParamsSource::Mapping(&params.base.extra.0)),
    };
    let mut collected: Collected<LLMAsAJudgeGuardrail<GuardCompletionError>> = Collected(None);
    let guard = initialize_guardrail(
        &judge_params,
        &entry,
        Arc::new(RouterJudge(Arc::clone(completion))),
        &mut collected,
    )
    .map_err(RouterKindError::from)?;
    Ok(LiveGuardrail::Vendor(Box::new(JudgeHook {
        guard,
        base: base.clone(),
        sink: Arc::clone(&ports.sink),
    })))
}

// LiteLLM reads mode and default_on off the parsed params and the judge's own keys off the raw mapping
fn parsed_params(params: &LitellmParams) -> Result<JudgeParams, serde_json::Error> {
    let encoded = serde_json::to_vec(&params.mode)?;
    Ok(JudgeParams {
        judge_model: None,
        criteria: None,
        overall_threshold: None,
        on_failure: None,
        mode: Some(serde_json::from_slice::<EventHookParameter>(&encoded)?),
        default_on: params.base.fields.default_on,
    })
}

impl VendorHook for JudgeHook {
    fn class_name(&self) -> &'static str {
        "LLMAsAJudgeGuardrail"
    }

    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            apply_guardrail: true,
            filter_listed_models: false,
            request: RequestHooks::default(),
            post_call: PostCallHooks::default(),
            headers: HeaderHooks::default(),
            streaming: StreamingHooks::default(),
        }
    }

    // the judge's gate takes a plain fn base, so it runs with a pass-through base and the held base gate follows
    fn should_run_guardrail(
        &self,
        base: &GuardrailBase,
        data: &Object,
        event: GuardrailEventHooks,
    ) -> Result<bool, GuardrailSelectionError> {
        let call = GuardrailCallData {
            litellm_params: data.get("litellm_params").cloned(),
            rest: BTreeMap::new(),
        };
        if !judge_should_run(&call, judge_event(event), |_call, _event| true) {
            return Ok(false);
        }
        base.should_run_guardrail(data, event, &BTreeSet::new())
    }

    fn apply_guardrail<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        input_type: GuardrailInputType,
        log: Option<&'call mut GuardrailLogTarget>,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        Box::pin(judge_apply(self, inputs, data, input_type, log))
    }
}

const fn judge_event(event: GuardrailEventHooks) -> GuardrailEventHook {
    match event {
        GuardrailEventHooks::PreCall => GuardrailEventHook::PreCall,
        GuardrailEventHooks::PostCall => GuardrailEventHook::PostCall,
        GuardrailEventHooks::DuringCall => GuardrailEventHook::DuringCall,
        GuardrailEventHooks::LoggingOnly => GuardrailEventHook::LoggingOnly,
        GuardrailEventHooks::PreMcpCall => GuardrailEventHook::PreMcpCall,
        GuardrailEventHooks::DuringMcpCall => GuardrailEventHook::DuringMcpCall,
        GuardrailEventHooks::PostMcpCall => GuardrailEventHook::PostMcpCall,
        GuardrailEventHooks::RealtimeInputTranscription => {
            GuardrailEventHook::RealtimeInputTranscription
        }
    }
}
