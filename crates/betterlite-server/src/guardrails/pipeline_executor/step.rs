use std::sync::Arc;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_core::routes::CallType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_deployment::markers::{PreCallMarkers as _, PreCallToken};
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GuardrailSkipFlags;
use betterlite_guardrails::guardrail_translation::BaseTranslation;
use betterlite_guardrails::streaming_rewrite::callback::StepCallback as _;
use betterlite_guardrails::streaming_rewrite::step::{StreamingStep, run_streaming_step};
use betterlite_guardrails::unified_dispatch::registry::ResponseKind;
use betterlite_policy::pipeline::{PipelineStep, StepOutcome};
use serde::Deserialize as _;
use serde::de::value::{Error as ValueError, StrDeserializer};

use super::data::{
    append_guardrail_information, extract_error_message, recorded_guardrail_information,
    response_data, set_step_guardrails,
};
use super::error::PipelineExecError;
use super::hooks::{
    OwnGuardrailHooks, OwnPostCall, OwnPreCall, PipelineGuardrail, PipelineGuardrailLookup,
    PipelineUnifiedHooks, StepGuardrail,
};
use crate::guardrails::unified_guardrail::hooks::{
    CallResponse, GuardrailToRun, HookRequest, InputCall,
};
use crate::guardrails::unified_stream::round::request_log_target;

// Everything one execute_steps call gives every step it runs; the mode stays text because LiteLLM's is
pub struct StepSetup<'a, T> {
    pub mode: &'a str,
    pub principal: &'a Principal,
    pub user_api_key_dict: &'a UserApiKey,
    pub call_type: &'a str,
    pub raw_request_snapshot: Option<&'a RequestData>,
    pub endpoint_translation: Option<&'a T>,
    pub lookup: &'a dyn PipelineGuardrailLookup,
    pub unified: &'a dyn PipelineUnifiedHooks,
    pub own_hooks: &'a dyn OwnGuardrailHooks,
    pub pre_call_token: &'a PreCallToken,
    pub record_applied: fn(&mut RequestData, &str),
}

// What one hook answered, in the shape the step result classifies
pub enum HookAnswer {
    Unchanged,
    Data(RequestData),
    Replacement(GuardrailValue),
}

// LiteLLM's four-tuple from _run_step: the outcome, the data the step returns, the detail and the exception
pub struct StepAnswer {
    pub outcome: StepOutcome,
    pub modified_data: Option<RequestData>,
    pub error_detail: Option<String>,
    pub failure: Option<GuardrailFailure>,
}

// whether the mode switch ran a hook or answered on its own, as the missing translation does
pub enum Arm {
    Hooked(HookAnswer),
    Finished(StepAnswer),
}

#[derive(Clone, Copy)]
pub struct StepCall<'a> {
    pub step: &'a PipelineStep,
    pub guardrail: &'a dyn PipelineGuardrail,
}

// LiteLLM's _run_step over the data it may rewrite
pub async fn run_step<T>(
    step: &PipelineStep,
    working: &mut RequestData,
    chunks: Option<&mut Vec<StreamItem>>,
    setup: &StepSetup<'_, T>,
) -> Result<StepAnswer, PipelineExecError>
where
    T: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync,
{
    let Some(guardrail) = setup.lookup.find(&step.guardrail) else {
        tracing::warn!(
            "Pipeline: guardrail '{}' not found in callbacks",
            step.guardrail
        );
        return Ok(StepAnswer {
            outcome: StepOutcome::Error,
            modified_data: None,
            error_detail: Some(format!("Guardrail '{}' not found", step.guardrail)),
            failure: None,
        });
    };
    let call = StepCall {
        step,
        guardrail: guardrail.as_ref(),
    };
    let mut payload = prepare_hook_input(working, call, setup.raw_request_snapshot)?;
    let counted: &RequestData = match &payload {
        Some(fields) => fields,
        None => &*working,
    };
    let before = recorded_guardrail_information(counted).len();
    let answer = match dispatch(call, working, payload.as_mut(), chunks, setup).await {
        Ok(Arm::Hooked(hooked)) => classify(hooked, call.guardrail.scan_raw_request()),
        Ok(Arm::Finished(answer)) => answer,
        Err(failure) => classify_failure(failure, &call.step.guardrail),
    };
    if let Some(payload) = payload {
        let gained = recorded_guardrail_information(&payload)
            .get(before..)
            .unwrap_or(&[]);
        append_guardrail_information(working, gained);
    }
    Ok(answer)
}

// LiteLLM's _prepare_hook_input: the override always lands on the working data, the raw copy only when chosen
fn prepare_hook_input(
    working: &mut RequestData,
    call: StepCall<'_>,
    raw_request_snapshot: Option<&RequestData>,
) -> Result<Option<RequestData>, PipelineExecError> {
    set_step_guardrails(working, &call.step.guardrail)?;
    if !call.guardrail.scan_raw_request() {
        return Ok(None);
    }
    let Some(snapshot) = raw_request_snapshot else {
        return Ok(None);
    };
    let mut payload = snapshot.clone();
    set_step_guardrails(&mut payload, &call.step.guardrail)?;
    Ok(Some(payload))
}

async fn dispatch<T>(
    call: StepCall<'_>,
    working: &mut RequestData,
    payload: Option<&mut RequestData>,
    chunks: Option<&mut Vec<StreamItem>>,
    setup: &StepSetup<'_, T>,
) -> Result<Arm, GuardrailFailure>
where
    T: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync,
{
    match (setup.mode, chunks) {
        ("pre_call", chunks) => {
            let unified = call.guardrail.supports_unified_execution() && chunks.is_none();
            pre_call_arm(call, payload, working, unified, setup)
                .await
                .map(Arm::Hooked)
        }
        ("post_call", Some(frames)) => stream_arm(call, payload, working, frames, setup).await,
        ("post_call", None) => post_call_arm(call, working, payload, setup)
            .await
            .map(Arm::Hooked),
        (other_mode, _) => Ok(Arm::Finished(StepAnswer {
            outcome: StepOutcome::Error,
            modified_data: None,
            error_detail: Some(format!("Unsupported pipeline mode: {other_mode}")),
            failure: None,
        })),
    }
}

async fn pre_call_arm<T>(
    call: StepCall<'_>,
    payload: Option<&mut RequestData>,
    working: &mut RequestData,
    unified: bool,
    setup: &StepSetup<'_, T>,
) -> Result<HookAnswer, GuardrailFailure>
where
    T: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync,
{
    let outcome = match payload {
        Some(fields) => call_pre(call, fields, unified, setup).await?,
        None => call_pre(call, &mut *working, unified, setup).await?,
    };
    let base = call.guardrail.guardrail_base();
    base.mark_pre_call_hook_ran(setup.pre_call_token, working);
    match outcome {
        PreCallOutcome::Data(mut returned) => {
            base.mark_pre_call_hook_ran(setup.pre_call_token, &mut returned);
            Ok(HookAnswer::Data(returned))
        }
        PreCallOutcome::Unchanged | PreCallOutcome::Text(_) => Ok(HookAnswer::Unchanged),
        PreCallOutcome::Failure(failure) => Err(*failure),
    }
}

async fn call_pre<T>(
    call: StepCall<'_>,
    data: &mut RequestData,
    unified: bool,
    setup: &StepSetup<'_, T>,
) -> Result<PreCallOutcome, GuardrailFailure>
where
    T: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync,
{
    if unified {
        return unified_pre(call, data, setup).await;
    }
    setup
        .own_hooks
        .pre_call(OwnPreCall {
            guardrail_name: &call.step.guardrail,
            data,
            user_api_key_dict: setup.user_api_key_dict,
            call_type: setup.call_type,
        })
        .await
}

// LiteLLM's UnifiedLLMGuardrails.async_pre_call_hook, with the guardrail as a typed argument
async fn unified_pre<T>(
    call: StepCall<'_>,
    data: &mut RequestData,
    setup: &StepSetup<'_, T>,
) -> Result<PreCallOutcome, GuardrailFailure>
where
    T: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync,
{
    let Some(call_type) = call_type_named(setup.call_type) else {
        return Ok(PreCallOutcome::Data(data.clone()));
    };
    let callback = StepGuardrail {
        handle: call.guardrail,
        own_hooks: setup.own_hooks,
        name: &call.step.guardrail,
    };
    let to_run = GuardrailToRun {
        guardrail: Arc::new(callback),
        base: Arc::clone(call.guardrail.guardrail_base()),
        skip_flags: GuardrailSkipFlags::default(),
    };
    let mut logging = request_log_target(data);
    let logged = logging_call_type(data);
    setup
        .unified
        .pre_call(InputCall {
            guardrail: Some(&to_run),
            request: HookRequest {
                data: &mut *data,
                user_api_key_dict: setup.user_api_key_dict,
                principal: setup.principal,
                logging_obj: logging.as_mut(),
                logging_call_type: logged,
            },
            call_type,
        })
        .await?;
    Ok(PreCallOutcome::Data(data.clone()))
}

async fn post_call_arm<T>(
    call: StepCall<'_>,
    working: &mut RequestData,
    payload: Option<&mut RequestData>,
    setup: &StepSetup<'_, T>,
) -> Result<HookAnswer, GuardrailFailure>
where
    T: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync,
{
    let callback = StepGuardrail {
        handle: call.guardrail,
        own_hooks: setup.own_hooks,
        name: &call.step.guardrail,
    };
    let shared = payload.is_none();
    if callback.supports_unified_execution() {
        return unified_post(call, shared, working, setup).await;
    }
    let mut stored = response_data(working);
    let present = stored.is_some();
    let replacement = setup
        .own_hooks
        .post_call_success(OwnPostCall {
            guardrail_name: &call.step.guardrail,
            data: &mut *working,
            user_api_key_dict: setup.user_api_key_dict,
            response: &mut stored,
        })
        .await?;
    if present && let Some(value) = stored {
        working.insert("response".to_owned(), value);
    }
    Ok(match replacement {
        Some(value) => HookAnswer::Replacement(value),
        None => HookAnswer::Unchanged,
    })
}

// LiteLLM's UnifiedLLMGuardrails.async_post_call_success_hook; a raw-snapshot step is skipped, as there
async fn unified_post<T>(
    call: StepCall<'_>,
    shared: bool,
    working: &mut RequestData,
    setup: &StepSetup<'_, T>,
) -> Result<HookAnswer, GuardrailFailure>
where
    T: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync,
{
    let callback = StepGuardrail {
        handle: call.guardrail,
        own_hooks: setup.own_hooks,
        name: &call.step.guardrail,
    };
    let to_run = if shared {
        Some(GuardrailToRun {
            guardrail: Arc::new(callback),
            base: Arc::clone(call.guardrail.guardrail_base()),
            skip_flags: GuardrailSkipFlags::default(),
        })
    } else {
        None
    };
    let body = response_data(working).unwrap_or(GuardrailValue::Null);
    let logged = logging_call_type(working);
    let mut logging = request_log_target(working);
    let checked = setup
        .unified
        .post_call_success(
            to_run.as_ref(),
            HookRequest {
                data: &mut *working,
                user_api_key_dict: setup.user_api_key_dict,
                principal: setup.principal,
                logging_obj: logging.as_mut(),
                logging_call_type: logged,
            },
            CallResponse {
                body,
                kind: ResponseKind::Other,
            },
        )
        .await?;
    Ok(match checked {
        Some(GuardrailValue::Null) | None => HookAnswer::Unchanged,
        Some(value) => HookAnswer::Replacement(value),
    })
}

async fn stream_arm<T>(
    call: StepCall<'_>,
    payload: Option<&mut RequestData>,
    working: &mut RequestData,
    frames: &mut Vec<StreamItem>,
    setup: &StepSetup<'_, T>,
) -> Result<Arm, GuardrailFailure>
where
    T: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync,
{
    let Some(translation) = setup.endpoint_translation else {
        return Ok(Arm::Finished(StepAnswer {
            outcome: StepOutcome::Error,
            modified_data: None,
            error_detail: Some(format!(
                "Guardrail '{}' cannot run on a stream without an endpoint translation",
                call.step.guardrail
            )),
            failure: None,
        }));
    };
    let callback = StepGuardrail {
        handle: call.guardrail,
        own_hooks: setup.own_hooks,
        name: &call.step.guardrail,
    };
    let hook_input = match payload {
        Some(fields) => fields,
        None => &mut *working,
    };
    let mut logging = request_log_target(working);
    run_streaming_step(
        &callback,
        translation,
        StreamingStep {
            guardrail: &call.step.guardrail,
            streaming_chunks: frames,
            hook_input,
            user_api_key_dict: setup.user_api_key_dict,
            principal: setup.principal,
            logging_obj: logging.as_mut(),
        },
        setup.record_applied,
    )
    .await?;
    Ok(Arm::Hooked(HookAnswer::Unchanged))
}

// A normal return passes with whatever the step hands on; a scan_raw_request step hands nothing on
fn classify(hooked: HookAnswer, scans_raw: bool) -> StepAnswer {
    let modified_data = if scans_raw {
        None
    } else {
        match hooked {
            HookAnswer::Unchanged => None,
            HookAnswer::Data(data) => Some(data),
            HookAnswer::Replacement(value) => {
                Some(RequestData::from([("response".to_owned(), value)]))
            }
        }
    };
    StepAnswer {
        outcome: StepOutcome::Pass,
        modified_data,
        error_detail: None,
        failure: None,
    }
}

// B5471 separates a guardrail's block from its own trouble; the exception is kept either way
fn classify_failure(failure: GuardrailFailure, guardrail_name: &str) -> StepAnswer {
    if failure.is_intervention() {
        let detail = extract_error_message(&failure);
        return StepAnswer {
            outcome: StepOutcome::Fail,
            modified_data: None,
            error_detail: Some(detail),
            failure: Some(failure),
        };
    }
    let detail = unexpected_text(&failure);
    tracing::error!("Pipeline: unexpected error from guardrail '{guardrail_name}': {detail}");
    StepAnswer {
        outcome: StepOutcome::Error,
        modified_data: None,
        error_detail: Some(detail),
        failure: Some(failure),
    }
}

// str(HTTPException) keeps the status even on an empty detail; every other failure is its own text
fn unexpected_text(failure: &GuardrailFailure) -> String {
    match failure {
        GuardrailFailure::Http { status, .. } | GuardrailFailure::HttpObject { status, .. } => {
            format!("{status}: {failure}")
        }
        GuardrailFailure::ModifyResponse(_)
        | GuardrailFailure::GuardrailRaised { .. }
        | GuardrailFailure::BlockedPii { .. }
        | GuardrailFailure::SensitiveDataRoute(_)
        | GuardrailFailure::Undeliverable(_)
        | GuardrailFailure::Other(_) => failure.to_string(),
    }
}

// the same parse serves the mode's call type and the logging object's
fn call_type_named(name: &str) -> Option<CallType> {
    let deserializer = StrDeserializer::<ValueError>::new(name);
    CallType::deserialize(deserializer).ok()
}

// LiteLLM's litellm_logging_obj.call_type, which only the post-call fallback reads
fn logging_call_type(data: &RequestData) -> Option<CallType> {
    let GuardrailValue::Object(logging) = data.get("litellm_logging_obj")? else {
        return None;
    };
    let GuardrailValue::Text(name) = logging.get("call_type")? else {
        return None;
    };
    call_type_named(name)
}
