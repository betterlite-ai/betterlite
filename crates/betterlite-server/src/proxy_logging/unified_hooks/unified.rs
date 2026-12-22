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
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrail_dispatch::callback::LiveCallback;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::{convert, proxy_error};
use serde::Deserialize as _;
use serde::de::value::{Error as ValueError, StrDeserializer};

use super::hooks::{InnerHooks, ProductionUnifiedHooks};
use super::kind::response_kind;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback as _, PreCallReturn, ProxyCallback,
};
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
        match hook {
            GuardrailHook::PreCall => {
                run_pre_call(self.unified.as_ref(), &guardrail_run, &mut input, data).await
            }
            GuardrailHook::DuringCall => {
                run_during_call(self.unified.as_ref(), &guardrail_run, &mut input, data).await
            }
            GuardrailHook::PostCall(response) => {
                run_post_call(
                    self.unified.as_ref(),
                    &guardrail_run,
                    &mut input,
                    &response,
                    data,
                )
                .await
            }
        }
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

fn hook_request(input: &mut HookInput) -> HookRequest<'_> {
    HookRequest {
        data: &mut input.request,
        user_api_key_dict: &input.key_fields,
        principal: &input.principal,
        logging_obj: input.target.as_mut(),
        logging_call_type: input.logged,
    }
}

async fn run_pre_call<G>(
    hooks: &InnerHooks,
    run: &GuardrailToRun<G>,
    input: &mut HookInput,
    data: &mut JsonMap,
) -> Result<HookAnswer, ProxyHookError>
where
    G: GuardrailContract + Send + Sync,
{
    let before = input.request.clone();
    let call_type = input.call_type;
    let call = InputCall {
        guardrail: Some(run),
        request: hook_request(input),
        call_type,
    };
    hooks
        .pre_call(call)
        .await
        .map_err(|failure| proxy_error(&failure))?;
    write_request(data, &mut input.request, &before)?;
    Ok(HookAnswer::PreCall(PreCallReturn::Unchanged))
}

async fn run_during_call<G>(
    hooks: &InnerHooks,
    run: &GuardrailToRun<G>,
    input: &mut HookInput,
    data: &mut JsonMap,
) -> Result<HookAnswer, ProxyHookError>
where
    G: GuardrailContract + Send + Sync,
{
    let before = input.request.clone();
    let call_type = input.call_type;
    let call = InputCall {
        guardrail: Some(run),
        request: hook_request(input),
        call_type,
    };
    hooks
        .moderation(call)
        .await
        .map_err(|failure| proxy_error(&failure))?;
    write_request(data, &mut input.request, &before)?;
    Ok(HookAnswer::DuringCall)
}

async fn run_post_call<G>(
    hooks: &InnerHooks,
    run: &GuardrailToRun<G>,
    input: &mut HookInput,
    response: &JsonValue,
    data: &mut JsonMap,
) -> Result<HookAnswer, ProxyHookError>
where
    G: GuardrailContract + Send + Sync,
{
    let before = input.request.clone();
    let body: GuardrailValue = convert(response)?;
    let kind = response_kind(&body);
    let checked = hooks
        .post_call_success(Some(run), hook_request(input), CallResponse { body, kind })
        .await
        .map_err(|failure| proxy_error(&failure))?;
    write_request(data, &mut input.request, &before)?;
    let answer = checked.as_ref().map(convert).transpose()?;
    Ok(HookAnswer::PostCall(answer))
}

fn write_request(
    data: &mut JsonMap,
    request: &mut BTreeMap<String, GuardrailValue>,
    before: &BTreeMap<String, GuardrailValue>,
) -> Result<(), ProxyHookError> {
    if request == before {
        return Ok(());
    }
    let value = GuardrailValue::Object(take(request));
    *data = convert(&value)?;
    Ok(())
}

#[must_use]
pub(super) fn logging_call_type(data: &BTreeMap<String, GuardrailValue>) -> Option<CallType> {
    let GuardrailValue::Object(logging) = data.get("litellm_logging_obj")? else {
        return None;
    };
    let GuardrailValue::Text(name) = logging.get("call_type")? else {
        return None;
    };
    let deserializer = StrDeserializer::<ValueError>::new(name);
    CallType::deserialize(deserializer).ok()
}

#[must_use]
pub(super) fn request_log_target(
    request: &BTreeMap<String, GuardrailValue>,
) -> Option<GuardrailLogTarget> {
    let GuardrailValue::Object(logging) = request.get("litellm_logging_obj")? else {
        return None;
    };
    let litellm_params = object_field(logging, "litellm_params");
    let model_call_params = object_field(logging, "model_call_details")
        .and_then(|details| object_field(&details, "litellm_params"));
    Some(GuardrailLogTarget {
        litellm_params,
        model_call_params,
    })
}

fn object_field(
    fields: &BTreeMap<String, GuardrailValue>,
    key: &str,
) -> Option<BTreeMap<String, GuardrailValue>> {
    let Some(GuardrailValue::Object(inner)) = fields.get(key) else {
        return None;
    };
    Some(inner.clone())
}
