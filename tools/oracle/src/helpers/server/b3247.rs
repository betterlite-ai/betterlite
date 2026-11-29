use std::collections::BTreeMap;
use std::future::ready;
use std::sync::Arc;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_core::guardrails::streaming_rewrite::traits::{
    ApplySurface, HookSurface, PostCallSurface,
};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::{GuardrailFailure, ModifyResponseFailure};
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_policy::pipeline::{PipelineMode, PipelineStep, StepOutcome};
use betterlite_server::guardrails::pipeline_executor::data::{
    action_for_outcome, append_guardrail_information, carry_guardrail_records,
    extract_error_message, policy_object, restore_request_guardrails,
};
use betterlite_server::guardrails::pipeline_executor::executor::{
    ExecuteSteps, NoEndpointTranslation, PipelineExecutor,
};
use betterlite_server::guardrails::pipeline_executor::hooks::{
    HookFuture, OwnGuardrailHooks, OwnPostCall, OwnPreCall, PipelineGuardrail,
    PipelineUnifiedHooks, RegisteredEntry, RegisteredGuardrails, StepGuardrail,
};
use betterlite_server::guardrails::unified_guardrail::hooks::{
    CallResponse, GuardrailToRun, HookRequest, InputCall,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::runtime::Builder;

const CALLER: &str = r#"{"principal_type":"human","subject":"sub","auth_method":"api_key"}"#;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            Input::RestoreRequestGuardrails { working, request } => {
                Ok(policy_object(&restore_request_guardrails(working, request)))
            }
            Input::ActionForOutcome { step, outcome } => {
                let action = action_for_outcome(step, *outcome);
                serde_json::to_value(action).or_value_error()
            }
            Input::ExtractErrorMessage { failure } => {
                Ok(Value::String(extract_error_message(&failure.failure())))
            }
            Input::AppendGuardrailInformation { data, entries } => {
                let mut appended = data.clone();
                append_guardrail_information(&mut appended, entries);
                Ok(policy_object(&appended))
            }
            Input::CarryGuardrailInformation { working, request } => {
                let mut carried = request.clone();
                carry_guardrail_records(working, &mut carried);
                Ok(policy_object(&carried))
            }
            Input::ExecuteSteps {
                mode,
                steps,
                data,
                guardrails,
            } => run_execute_steps(*mode, steps, data, guardrails),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "function", rename_all = "snake_case")]
enum Input {
    RestoreRequestGuardrails {
        working: RequestData,
        request: RequestData,
    },
    ActionForOutcome {
        step: PipelineStep,
        outcome: StepOutcome,
    },
    ExtractErrorMessage {
        failure: FailureScript,
    },
    AppendGuardrailInformation {
        data: RequestData,
        entries: Vec<GuardrailValue>,
    },
    CarryGuardrailInformation {
        working: RequestData,
        request: RequestData,
    },
    ExecuteSteps {
        mode: PipelineMode,
        steps: Vec<PipelineStep>,
        data: RequestData,
        guardrails: Vec<GuardrailDocument>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum FailureScript {
    Http { status: u16, detail: String },
    Modify { message: String },
    Other { message: String },
}

impl FailureScript {
    fn failure(&self) -> GuardrailFailure {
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
struct GuardrailDocument {
    name: String,
    #[serde(default)]
    scan_raw_request: bool,
    pre: Script,
    post: Script,
}

#[derive(Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Script {
    None,
    Map { value: GuardrailValue },
    Echo,
    Http { status: u16, detail: String },
    Modify { message: String },
    Error { message: String },
}

struct ScriptedGuardrail {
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

struct ScriptedHooks {
    pre: BTreeMap<String, Script>,
    post: BTreeMap<String, Script>,
}

impl OwnGuardrailHooks for ScriptedHooks {
    fn pre_call<'a>(
        &'a self,
        call: OwnPreCall<'a>,
    ) -> HookFuture<'a, Result<PreCallOutcome, GuardrailFailure>> {
        let script = self
            .pre
            .get(call.guardrail_name)
            .cloned()
            .unwrap_or(Script::None);
        Box::pin(ready(pre_answer(&script, call.data)))
    }

    fn post_call_success<'a>(
        &'a self,
        call: OwnPostCall<'a>,
    ) -> HookFuture<'a, Result<Option<GuardrailValue>, GuardrailFailure>> {
        let script = self
            .post
            .get(call.guardrail_name)
            .cloned()
            .unwrap_or(Script::None);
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

struct NoUnifiedHooks;

impl PipelineUnifiedHooks for NoUnifiedHooks {
    fn pre_call<'scope, 'call>(
        &'scope self,
        _call: InputCall<'call, StepGuardrail<'call>>,
    ) -> HookFuture<'call, Result<(), GuardrailFailure>>
    where
        'scope: 'call,
    {
        Box::pin(ready(Err(GuardrailFailure::Other(
            "unified hooks are not scripted".to_owned(),
        ))))
    }

    fn post_call_success<'scope, 'call>(
        &'scope self,
        _guardrail: Option<&'call GuardrailToRun<StepGuardrail<'call>>>,
        _request: HookRequest<'call>,
        _response: CallResponse,
    ) -> HookFuture<'call, Result<Option<GuardrailValue>, GuardrailFailure>>
    where
        'scope: 'call,
    {
        Box::pin(ready(Err(GuardrailFailure::Other(
            "unified hooks are not scripted".to_owned(),
        ))))
    }
}

fn record_applied(data: &mut RequestData, guardrail_name: &str) {
    data.insert(
        "applied".to_owned(),
        GuardrailValue::Text(guardrail_name.to_owned()),
    );
}

fn scripted(document: &GuardrailDocument) -> Result<ScriptedGuardrail, Box<HelperError>> {
    let settings = GuardrailSettings {
        guardrail_name: Some(document.name.clone()),
        ..GuardrailSettings::default()
    };
    let base = GuardrailBase::new(settings, true).or_config_error()?;
    Ok(ScriptedGuardrail {
        name: document.name.clone(),
        scan_raw_request: document.scan_raw_request,
        base: Arc::new(base),
    })
}

fn executor(documents: &[GuardrailDocument]) -> Result<PipelineExecutor, Box<HelperError>> {
    let mut entries = Vec::new();
    let mut pre = BTreeMap::new();
    let mut post = BTreeMap::new();
    for document in documents {
        entries.push(RegisteredEntry(Arc::new(scripted(document)?)));
        pre.insert(document.name.clone(), document.pre.clone());
        post.insert(document.name.clone(), document.post.clone());
    }
    Ok(PipelineExecutor {
        lookup: Arc::new(RegisteredGuardrails(entries)),
        unified: Arc::new(NoUnifiedHooks),
        own_hooks: Arc::new(ScriptedHooks { pre, post }),
        pre_call_token: PreCallToken("b3247".to_owned()),
        record_applied,
    })
}

fn run_execute_steps(
    mode: PipelineMode,
    steps: &[PipelineStep],
    data: &RequestData,
    documents: &[GuardrailDocument],
) -> HelperResult {
    let executor = executor(documents)?;
    let caller: Principal = serde_json::from_str(CALLER).or_value_error()?;
    let runtime = Builder::new_current_thread().build().or_config_error()?;
    let mut request = data.clone();
    let result = runtime
        .block_on(
            executor.execute_steps::<NoEndpointTranslation>(ExecuteSteps {
                steps,
                mode,
                data: &mut request,
                user_api_key_dict: &caller,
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
