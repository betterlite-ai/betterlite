use std::collections::BTreeMap;
use std::mem::take;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrail_dispatch::callback::LiveCallback;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::{convert, proxy_error};
use betterlite_server_guardrails::guardrails::pipeline_executor::step::unified::logging_call_type;
use betterlite_server_guardrails::guardrails::unified_stream::round::request_log_target;

use super::hooks::{InnerHooks, ProductionUnifiedHooks};
use super::kind::response_kind;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{PreCallReturn, ProxyCallback};
use crate::guardrails::hook_execution::execute::{
    CallContext, GuardrailHook, HookAnswer, UnifiedCall, UnifiedHooks,
};
use crate::guardrails::pipeline_executor::hooks::{PipelineGuardrail, StepGuardrail};
use crate::guardrails::unified_guardrail::hooks::{
    CallResponse, GuardrailToRun, HookRequest, InputCall,
};

const KEY_PROJECTION: Projection<'static> = Projection {
    auth_method: AuthMethod::ApiKey,
    issuer: None,
    subject_fallback: None,
    scopes: &[],
    credential_ref: None,
    network: None,
};

struct HeldGuardrail<'call> {
    live: &'call LiveCallback,
    name: &'call str,
}

struct HookInput {
    request: BTreeMap<String, GuardrailValue>,
    key_fields: BTreeMap<String, GuardrailValue>,
    principal: Principal,
    target: Option<GuardrailLogTarget>,
    logged: Option<CallType>,
    call_type: HookCallType,
}

#[derive(Clone, Copy)]
enum InputHook {
    Pre,
    During,
}

#[async_trait]
impl UnifiedHooks for ProductionUnifiedHooks {
    async fn run(&self, call: UnifiedCall<'_>) -> Result<HookAnswer, ProxyHookError> {
        let UnifiedCall {
            guardrail: callback,
            hook,
            data,
            context,
        } = call;
        let mut input = hook_input(data, context)?;
        let held = held_guardrail(callback)?;
        let step = StepGuardrail {
            handle: held.live,
            own_hooks: self.own_hooks.as_ref(),
            name: held.name,
        };
        let guardrail_run = GuardrailToRun {
            base: Arc::clone(&held.live.base),
            guardrail: Arc::new(step),
            skip_flags: PipelineGuardrail::skip_flags(held.live),
        };
        let hooks = self.unified.as_ref();
        let before = input.request.clone();
        let outcome = match &hook {
            GuardrailHook::PreCall => {
                run_input_guardrail(hooks, &guardrail_run, &mut input, InputHook::Pre)
                    .await
                    .map(|()| HookAnswer::PreCall(PreCallReturn::Unchanged))
            }
            GuardrailHook::DuringCall => {
                run_input_guardrail(hooks, &guardrail_run, &mut input, InputHook::During)
                    .await
                    .map(|()| HookAnswer::DuringCall)
            }
            GuardrailHook::PostCall(response) => {
                run_post_call(hooks, &guardrail_run, &mut input, response).await
            }
        };
        write_request(data, &mut input.request, &before, held.name)?;
        outcome
    }
}

fn hook_input(data: &JsonMap, context: CallContext<'_>) -> Result<HookInput, ProxyHookError> {
    let params: OpaqueParams = convert(data)?;
    let (key_fields, principal) = caller_parts(context)?;
    let target = request_log_target(&params.0);
    let logged = logging_call_type(&params.0);
    Ok(HookInput {
        request: params.0,
        key_fields,
        principal,
        target,
        logged,
        call_type: context.call_type,
    })
}

fn caller_parts(
    context: CallContext<'_>,
) -> Result<(BTreeMap<String, GuardrailValue>, Principal), ProxyHookError> {
    if let Some(key) = context.user_api_key_dict {
        let fields: OpaqueParams = convert(key)?;
        return Ok((fields.0, principal_from_key(key, KEY_PROJECTION)));
    }
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
        .map_err(|error| ProxyHookError::Other(error.to_string()))?;
    Ok((BTreeMap::new(), principal_from_key(&key, KEY_PROJECTION)))
}

fn held_guardrail(callback: &dyn ProxyCallback) -> Result<HeldGuardrail<'_>, ProxyHookError> {
    let class = callback.class_name();
    let guardrail = callback
        .guardrail()
        .ok_or_else(|| ProxyHookError::Other(format!("{class} is not a guardrail callback")))?;
    let name = guardrail
        .guardrail_name()
        .ok_or_else(|| ProxyHookError::Other(format!("{class} has no guardrail name")))?;
    let live = guardrail
        .as_live()
        .ok_or_else(|| ProxyHookError::Other(format!("{class} has no live guardrail")))?;
    Ok(HeldGuardrail { live, name })
}

async fn run_input_guardrail(
    hooks: &InnerHooks,
    run: &GuardrailToRun<StepGuardrail<'_>>,
    input: &mut HookInput,
    phase: InputHook,
) -> Result<(), ProxyHookError> {
    let call_type = input.call_type;
    let call = InputCall {
        guardrail: Some(run),
        request: HookRequest {
            data: &mut input.request,
            user_api_key_dict: &input.key_fields,
            principal: &input.principal,
            logging_obj: input.target.as_mut(),
            logging_call_type: input.logged,
        },
        call_type,
    };
    let outcome = match phase {
        InputHook::Pre => hooks.pre_call(call).await,
        InputHook::During => hooks.moderation(call).await,
    };
    outcome.map_err(|failure| proxy_error(&failure))
}

async fn run_post_call(
    hooks: &InnerHooks,
    run: &GuardrailToRun<StepGuardrail<'_>>,
    input: &mut HookInput,
    response: &JsonValue,
) -> Result<HookAnswer, ProxyHookError> {
    let body: GuardrailValue = convert(response)?;
    let kind = response_kind(&body);
    let request = HookRequest {
        data: &mut input.request,
        user_api_key_dict: &input.key_fields,
        principal: &input.principal,
        logging_obj: input.target.as_mut(),
        logging_call_type: input.logged,
    };
    let checked = hooks
        .post_call_success(Some(run), request, CallResponse { body, kind })
        .await
        .map_err(|failure| proxy_error(&failure))?;
    let answer = checked.as_ref().map(convert).transpose()?;
    Ok(HookAnswer::PostCall(answer))
}

fn write_request(
    data: &mut JsonMap,
    request: &mut BTreeMap<String, GuardrailValue>,
    before: &BTreeMap<String, GuardrailValue>,
    guardrail_name: &str,
) -> Result<(), ProxyHookError> {
    remove_wrapper_record_when_guardrail_self_recorded(request, before, guardrail_name);
    if request == before {
        return Ok(());
    }
    let value = GuardrailValue::Object(take(request));
    *data = convert(&value)?;
    Ok(())
}

pub(super) fn remove_wrapper_record_when_guardrail_self_recorded(
    request: &mut BTreeMap<String, GuardrailValue>,
    before: &BTreeMap<String, GuardrailValue>,
    guardrail_name: &str,
) {
    let bucket_key = if request.contains_key("litellm_metadata") {
        "litellm_metadata"
    } else {
        "metadata"
    };
    let existing_count = standard_guardrail_record_count(before, bucket_key);
    let Some(GuardrailValue::Object(bucket)) = request.get_mut(bucket_key) else {
        return;
    };
    let Some(GuardrailValue::Array(records)) =
        bucket.get_mut("standard_logging_guardrail_information")
    else {
        return;
    };
    let guardrail_recorded_itself = records
        .iter()
        .skip(existing_count)
        .any(|record| has_guardrail_name(record, guardrail_name) && has_provider(record));
    if !guardrail_recorded_itself {
        return;
    }
    let mut index = 0_usize;
    records.retain(|record| {
        let is_existing = index < existing_count;
        index += 1;
        is_existing || !has_guardrail_name(record, guardrail_name) || has_provider(record)
    });
}

fn standard_guardrail_record_count(
    data: &BTreeMap<String, GuardrailValue>,
    bucket_key: &str,
) -> usize {
    let Some(GuardrailValue::Object(bucket)) = data.get(bucket_key) else {
        return 0;
    };
    let Some(GuardrailValue::Array(records)) = bucket.get("standard_logging_guardrail_information")
    else {
        return 0;
    };
    records.len()
}

fn has_guardrail_name(record: &GuardrailValue, expected: &str) -> bool {
    let GuardrailValue::Object(fields) = record else {
        return false;
    };
    matches!(fields.get("guardrail_name"), Some(GuardrailValue::Text(name)) if name == expected)
}

fn has_provider(record: &GuardrailValue) -> bool {
    let GuardrailValue::Object(fields) = record else {
        return false;
    };
    matches!(
        fields.get("guardrail_provider"),
        Some(GuardrailValue::Text(_))
    )
}
