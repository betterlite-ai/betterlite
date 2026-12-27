use std::sync::Arc;

use axum::http::HeaderMap;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;
use tokio::runtime::Handle;
use tokio::task::block_in_place;

use crate::auth::auth_headers::lowercased_headers;
use crate::failure_hook::hook::FailureKey;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pass_through_lifecycle::request_prep::errors::{HookError, PassThroughError};
use crate::pass_through_lifecycle::request_prep::types::{
    FailureCause, PreCallInput, ProxyHooks, ResponseView,
};
// ast-grep-ignore: no-long-names - ProxyLogging fixes this name
use crate::proxy_logging::state::route_hooks::post_call_response_headers_hook as headers_hook;
use crate::proxy_logging::state::route_hooks::{
    post_call_failure_hook, post_call_success_hook, pre_call_hook,
};
use crate::proxy_logging::state::{FailureCall, ProxyLogging};

// B6510's hook ports are synchronous and B8399's hooks async, so each call runs off the worker as the vertex counter's does
pub struct HooksAdapter {
    pub logging: Arc<ProxyLogging>,
}

impl ProxyHooks for HooksAdapter {
    fn pre_call_hook(&self, input: PreCallInput<'_>) -> Result<JsonMap, PassThroughError> {
        let call_type = input
            .call_type
            .parse::<CallType>()
            .map_or(HookCallType::Unlisted(input.call_type), HookCallType::Known);
        let hooked = block_in_place(|| {
            Handle::current().block_on(pre_call_hook(
                &self.logging,
                input.auth,
                Some(input.body.clone()),
                call_type,
                input.endpoint_type,
            ))
        });
        // the route reads the hooked body as `_parsed_body or {}`
        hooked
            .map(Option::unwrap_or_default)
            .map_err(|source| PassThroughError::HookRaised { source })
    }

    fn post_call_headers_hook(
        &self,
        data: &JsonMap,
        auth: &UserAPIKeyAuth,
        _response: &ResponseView,
        request_headers: &HeaderMap,
    ) -> Result<Option<IndexMap<String, String>>, PassThroughError> {
        let headers = lowercased_headers(request_headers);
        // LiteLLM hands the hook the httpx reply, which has no JSON form, so the hooks see null as on the evals route
        let added = block_in_place(|| {
            Handle::current().block_on(headers_hook(
                &self.logging,
                data,
                auth,
                &JsonValue::Null,
                Some(&headers),
            ))
        });
        Ok(Some(added.into_iter().collect()))
    }

    fn post_call_success_hook(
        &self,
        mut data: JsonMap,
        auth: &UserAPIKeyAuth,
        response: Json,
    ) -> Result<Json, PassThroughError> {
        let value = serde_json::to_value(response).map_err(|error| PassThroughError::Hook {
            source: HookError {
                message: error.to_string(),
            },
        })?;
        let answered = block_in_place(|| {
            Handle::current().block_on(post_call_success_hook(
                &self.logging,
                &mut data,
                auth,
                value,
            ))
        })
        .map_err(|source| PassThroughError::HookRaised { source })?;
        serde_json::from_value::<Json>(answered).map_err(|error| PassThroughError::Hook {
            source: HookError {
                message: error.to_string(),
            },
        })
    }

    fn post_call_failure_hook(
        &self,
        auth: &UserAPIKeyAuth,
        original_exception: &FailureCause,
        mut request_data: JsonMap,
        traceback: Option<String>,
    ) -> Result<(), PassThroughError> {
        let error = raised(original_exception);
        let call = FailureCall {
            request_data: &mut request_data,
            error: &error,
            auth,
            key: FailureKey {
                request_route: None,
                team_id: team_id(auth).map(str::to_owned),
                logged_key_metadata: JsonMap::new(),
            },
            error_type: None,
            route: None,
            traceback: traceback.as_deref(),
            logging: None,
        };
        // the pass-through route awaits the hook and drops the HTTPException a callback may answer
        let _transformed = block_in_place(|| {
            Handle::current().block_on(post_call_failure_hook(&self.logging, call))
        });
        Ok(())
    }
}

// the failure the handler caught, as the exception ProxyLogging's failure callbacks are handed
fn raised(original_exception: &FailureCause) -> ProxyHookError {
    match original_exception {
        FailureCause::ModifyResponse(modified) => {
            ProxyHookError::ModifyResponse(Box::new(modified.clone()))
        }
        FailureCause::Http(exception) => ProxyHookError::Http {
            status: exception.status,
            detail: exception.detail.clone(),
        },
        FailureCause::Proxy(exception) => ProxyHookError::Proxy(Box::new(exception.clone())),
        FailureCause::Other(message) => ProxyHookError::Other(message.clone()),
    }
}
