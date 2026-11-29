use std::collections::BTreeMap;
use std::future::ready;
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_core::guardrails::streaming_rewrite::traits::{
    ApplySurface, HookSurface, PostCallSurface,
};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::{GuardrailFailure, ModifyResponseFailure};
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_base::settings::{GuardrailSettings, GuardrailSwitches};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError};
use betterlite_server::guardrails::pipeline_executor::hooks::{
    HookFuture, OwnGuardrailHooks, OwnPostCall, OwnPreCall, PipelineGuardrail,
};
use serde::Deserialize;

type PreReply<'a> = HookFuture<'a, Result<PreCallOutcome, GuardrailFailure>>;
type PostReply<'a> = HookFuture<'a, Result<Option<GuardrailValue>, GuardrailFailure>>;

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum FailureScript {
    Http { status: u16, detail: String },
    Modify { message: String },
    Other { message: String },
}

impl FailureScript {
    pub(super) fn failure(&self) -> GuardrailFailure {
        match self {
            Self::Http { status, detail } => GuardrailFailure::Http {
                status: *status,
                detail: detail.clone(),
            },
            Self::Modify { message } => modify_failure(message),
            Self::Other { message } => GuardrailFailure::Other(message.clone()),
        }
    }
}

fn modify_failure(message: &str) -> GuardrailFailure {
    GuardrailFailure::ModifyResponse(Box::new(ModifyResponseFailure {
        message: message.to_owned(),
        model: "test".to_owned(),
        request_data: BTreeMap::new(),
        guardrail_name: None,
        detection_info: BTreeMap::new(),
        original_response: None,
    }))
}

#[derive(Deserialize)]
pub(super) struct GuardrailDocument {
    pub(super) name: String,
    #[serde(default)]
    pub(super) scan_raw_request: bool,
    pub(super) pre: Script,
    pub(super) post: Script,
}

#[derive(Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Script {
    None,
    Map { value: GuardrailValue },
    Echo,
    Http { status: u16, detail: String },
    Modify { message: String },
    Error { message: String },
}

pub(super) struct ScriptedGuardrail {
    name: String,
    scan_raw_request: bool,
    base: Arc<GuardrailBase>,
}

impl PipelineGuardrail for ScriptedGuardrail {
    fn guardrail_name(&self) -> Option<&str> {
        Some(&self.name)
    }

    fn guardrail_base(&self) -> &Arc<GuardrailBase> {
        &self.base
    }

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

    fn messages_cover_full_request(&self) -> bool {
        false
    }

    fn scan_raw_request(&self) -> bool {
        self.scan_raw_request
    }

    fn apply_guardrail<'a>(
        &'a self,
        inputs: GuardrailApiInputs,
        _request_data: &'a mut RequestData,
        _input_type: GuardrailInputType,
        _logging_obj: Option<&'a mut GuardrailLogTarget>,
    ) -> HookFuture<'a, Result<GuardrailApiInputs, GuardrailFailure>> {
        Box::pin(ready(Ok(inputs)))
    }
}

pub(super) struct ScriptedHooks {
    pub(super) pre: BTreeMap<String, Script>,
    pub(super) post: BTreeMap<String, Script>,
}

fn script_for(scripts: &BTreeMap<String, Script>, name: &str) -> Script {
    scripts.get(name).cloned().unwrap_or(Script::None)
}

impl OwnGuardrailHooks for ScriptedHooks {
    fn pre_call<'a>(&'a self, call: OwnPreCall<'a>) -> PreReply<'a> {
        let script = script_for(&self.pre, call.guardrail_name);
        Box::pin(ready(pre_answer(&script, call.data)))
    }

    fn post_call_success<'a>(&'a self, call: OwnPostCall<'a>) -> PostReply<'a> {
        let script = script_for(&self.post, call.guardrail_name);
        Box::pin(ready(post_answer(&script, call.response.as_ref())))
    }
}

fn pre_answer(script: &Script, data: &RequestData) -> Result<PreCallOutcome, GuardrailFailure> {
    match script {
        Script::None => Ok(PreCallOutcome::Unchanged),
        Script::Map {
            value: GuardrailValue::Object(fields),
        } => Ok(PreCallOutcome::Data(fields.clone())),
        Script::Map { .. } => Ok(PreCallOutcome::Unchanged),
        Script::Echo => Ok(PreCallOutcome::Data(data.clone())),
        Script::Http { status, detail } => Err(GuardrailFailure::Http {
            status: *status,
            detail: detail.clone(),
        }),
        Script::Modify { message } => Err(modify_failure(message)),
        Script::Error { message } => Err(GuardrailFailure::Other(message.clone())),
    }
}

fn post_answer(
    script: &Script,
    response: Option<&GuardrailValue>,
) -> Result<Option<GuardrailValue>, GuardrailFailure> {
    match script {
        Script::None => Ok(None),
        Script::Map { value } => Ok(Some(value.clone())),
        Script::Echo => Ok(response.cloned()),
        Script::Http { status, detail } => Err(GuardrailFailure::Http {
            status: *status,
            detail: detail.clone(),
        }),
        Script::Modify { message } => Err(modify_failure(message)),
        Script::Error { message } => Err(GuardrailFailure::Other(message.clone())),
    }
}

fn settings_for(name: &str) -> GuardrailSettings {
    GuardrailSettings {
        guardrail_name: Some(name.to_owned()),
        supported_event_hooks: None,
        event_hook: None,
        default_on: false,
        mask_request_content: false,
        mask_response_content: false,
        violation_message_template: None,
        end_session_after_n_fails: None,
        on_violation: None,
        realtime_violation_message: None,
        on_sensitive_data: None,
        sensitive_data_route_to_model: None,
        sticky_session_routing: true,
        run_in_parallel: false,
        scan_raw_request: false,
        only_scan_new_messages: false,
        timeout: None,
        switches: GuardrailSwitches::default(),
    }
}

pub(super) fn scripted(
    document: &GuardrailDocument,
) -> Result<ScriptedGuardrail, Box<HelperError>> {
    let base = GuardrailBase::new(settings_for(&document.name), true).or_config_error()?;
    Ok(ScriptedGuardrail {
        name: document.name.clone(),
        scan_raw_request: document.scan_raw_request,
        base: Arc::new(base),
    })
}
