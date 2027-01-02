use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use crate::app::inference::prompt_runtime::pre_call as logged_hook;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_error::rate_limit::{ProxyRateLimitError, ProxyRateLimitErrorInit};
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use serde::Deserialize as _;
use serde::de::IntoDeserializer as _;
use serde::de::value::{Error as NameError, StrDeserializer};

use super::compression::ArmingState;
use crate::guardrails::callback_caps::errors::{PreCallHookError, ProxyHookError};
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::walk::ports::PreCallMode;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::key::PreCallKey;
use crate::pre_call::ports::PreCallHooks;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::step::{finish_video_guardrails, is_video_prompt_route};
use crate::proxy_logging::ports::PreCall;
use crate::proxy_logging::state::{ProxyLogging, callbacks};
use crate::proxy_logging::stream_guardrails::stream_parts;
use betterlite_core::api::responses_create_call::deps::prompt_status;
use betterlite_core::api::responses_provider_selection::prompting::PromptManagerError;

// the v3 and legacy limiters raise ProxyRateLimitError, which reaches the hook's caller as a 429 proxy exception
const RATE_LIMIT_CODE: &str = "429";
pub(super) const RAISED_STATUS: u16 = 500;

// proxy_logging_obj.pre_call_hook with LiteLLM's default endpoint type and the step's one flag
pub(super) struct ProxyPreCallHooks {
    pub(super) logging: Arc<ProxyLogging>,
    pub(super) context: ArmingState,
}

type ActiveHooks = (Arc<PreCallHook>, Vec<Arc<dyn ProxyCallback>>);

impl ProxyPreCallHooks {
    async fn active_hooks(&self) -> Result<Option<ActiveHooks>, PreCallFailure> {
        let context = self
            .context
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        let installed = self
            .logging
            .pre_call
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(hook) = installed else {
            return Ok(None);
        };
        let mut listed = callbacks::callbacks(&self.logging).await;
        listed.retain(|callback| {
            callback
                .guardrail()
                .and_then(|guard| guard.guardrail_name())
                .is_none_or(|name| !context.suppressed_guardrails.contains(name))
        });
        Ok(Some((hook, listed)))
    }
}

#[async_trait]
impl<K> PreCallHooks<K> for ProxyPreCallHooks
where
    K: PreCallKey + Borrow<UserAPIKeyAuth>,
{
    async fn pre_call_hook(
        &self,
        key: &K,
        data: JsonMap,
        route_type: RouteType,
        skip_guardrails: bool,
    ) -> Result<JsonMap, PreCallFailure> {
        let Some((hook, listed)) = self.active_hooks().await? else {
            return Ok(data);
        };
        let mode = if skip_guardrails {
            PreCallMode::SkipGuardrails
        } else {
            PreCallMode::Full
        };
        let call_id = data
            .get("litellm_call_id")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let call = PreCall {
            key: key.borrow(),
            data: Some(data),
            call_type: hook_call_type(route_type),
            endpoint_type: EndpointType::Generic,
            callbacks: &listed,
        };
        logged_hook::run(&hook, call, mode)
            .await
            .map(Option::unwrap_or_default)
            .map_err(|error| route_failure(error, route_type, call_id, &self.logging))
    }
}

fn route_failure(
    error: PreCallHookError,
    route: RouteType,
    call_id: Option<String>,
    logging: &ProxyLogging,
) -> PreCallFailure {
    if !is_video_prompt_route(route) {
        return hook_failure(error);
    }
    if let Some(parts) = stream_parts(logging) {
        finish_video_guardrails(&parts.pipelines.hooks);
    }
    // The video endpoints wrap guardrail rejections through the common API exception handler.
    if let PreCallHookError::Hook(ProxyHookError::GuardrailRaised {
        message, status, ..
    }) = error
    {
        let mut exception = proxy_exception(message, openai_error_type_for(status), status);
        if let Some(id) = call_id {
            exception.headers.insert("x-litellm-call-id".to_owned(), id);
        }
        return PreCallFailure::Proxy(Box::new(exception));
    }
    hook_failure(error)
}

// LiteLLM hands the hooks the route type as a string, which CallTypes may not name
pub(super) fn hook_call_type(route_type: RouteType) -> HookCallType {
    let name = <&'static str>::from(route_type);
    let deserializer: StrDeserializer<'static, NameError> = name.into_deserializer();
    CallType::deserialize(deserializer).map_or(HookCallType::Unlisted(name), HookCallType::Known)
}

pub(super) fn hook_failure<Failure>(failure: Failure) -> PreCallFailure
where
    PreCallHookError: From<Failure>,
{
    let error = match PreCallHookError::from(failure) {
        PreCallHookError::Hook(error) => error,
        PreCallHookError::Prompt(prompt) => return prompt_failure(prompt),
    };
    match error {
        ProxyHookError::Proxy(exception) if exception.code == RATE_LIMIT_CODE => {
            rate_limited(*exception)
        }
        ProxyHookError::Proxy(exception) => PreCallFailure::Proxy(exception),
        ProxyHookError::Http { status, detail } => PreCallFailure::Http {
            status,
            detail: JsonValue::String(detail),
        },
        ProxyHookError::GuardrailRaised {
            message, status, ..
        } => PreCallFailure::Http {
            status,
            detail: JsonValue::String(message),
        },
        raised @ (ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Provider { .. }
        | ProxyHookError::Other(_)) => PreCallFailure::Proxy(Box::new(proxy_exception(
            raised.to_string(),
            openai_error_type_for(RAISED_STATUS),
            RAISED_STATUS,
        ))),
    }
}

fn prompt_failure(prompt: PromptManagerError) -> PreCallFailure {
    let (message, status) = match prompt.source {
        Some(source) => (source.to_string(), prompt_status(&source)),
        None => (prompt.message, RAISED_STATUS),
    };
    let exception = proxy_exception(message, openai_error_type_for(status), status);
    PreCallFailure::Proxy(Box::new(exception))
}

fn rate_limited(exception: ProxyException) -> PreCallFailure {
    let headers = exception
        .headers
        .iter()
        .map(|(name, value)| (name.clone(), JsonValue::String(value.clone())))
        .collect();
    let detail = if exception.provider_specific_fields.is_empty() {
        JsonValue::String(exception.message.clone())
    } else {
        JsonValue::from_iter(exception.provider_specific_fields.clone())
    };
    let init = ProxyRateLimitErrorInit {
        detail,
        headers: Some(headers),
        category: None,
        rate_limit_type: None,
        model: None,
        llm_provider: None,
    };
    match ProxyRateLimitError::new(init) {
        Ok(mut limited) => {
            limited.message = exception.message;
            PreCallFailure::RateLimited(Box::new(limited))
        }
        Err(error) => {
            tracing::warn!(%error, "the rate limit rejection keeps its proxy exception form");
            PreCallFailure::Proxy(Box::new(exception))
        }
    }
}

// a ProxyException with no param; a plain exception from a hook reaches the route's handler, which answers it as a 500
pub(super) fn proxy_exception(message: String, error_type: &str, status: u16) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type: error_type.to_owned(),
        param: None,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}
