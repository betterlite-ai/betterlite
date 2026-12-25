use std::sync::Arc;

use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::responses_create::bridge::Created;
use betterlite_core::api::responses_hook_policy::callbacks::{CallbackValue, PolicyCallback};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::hooks::{
    HookError, failure_deployment_hook, success_deployment_hook,
};
use betterlite_sdk::call_wrapper::error::plain_error;
use serde_json::value::to_raw_value;

use super::SdkHooks;
use super::messages::status_class;

// litellm.aresponses' name, the call type its client wrapper hands every deployment hook
pub const CALL_TYPE: &str = "aresponses";

// what keeps the success hooks from answering a complete create
#[derive(Debug, thiserror::Error)]
pub enum SuccessHookError {
    #[error(transparent)]
    Body(#[from] ResponseRewriteError),
    #[error(transparent)]
    Raw(#[from] serde_json::Error),
    #[error(transparent)]
    Hook(#[from] HookError),
}

// the wrapper raises what the hook raised, and the proxy answers it as a 500
impl From<SuccessHookError> for DispatchError {
    fn from(error: SuccessHookError) -> Self {
        Self::Rejected {
            status: 500,
            error_type: String::new(),
            param: None,
            code: "500".to_owned(),
            message: error.to_string(),
        }
    }
}

// litellm.callbacks as B2415's continuation walks it; only the sync handler reads the pre-hook flag, and the gateway runs aresponses
#[must_use]
pub fn policy_callbacks(hooks: &SdkHooks) -> Vec<CallbackValue> {
    hooks
        .agentic
        .iter()
        .map(|agentic| {
            CallbackValue::Object(PolicyCallback {
                name: agentic.callback_name().to_owned(),
                overrides_pre_hook: false,
                agentic: Some(Arc::clone(agentic)),
            })
        })
        .collect()
}

// The wrapper's exits around one sent create; a hook that raises on the answer reaches the client as the wrapper's raise does
pub async fn settle(
    hooks: &SdkHooks,
    request: &RequestMap,
    sent: Result<ResponsesResult, DispatchError>,
) -> Result<ResponsesResult, DispatchError> {
    match sent {
        Err(error) => Err(failed(hooks, request, error).await),
        Ok(created) => answered(hooks, request, created)
            .await
            .map_err(DispatchError::from),
    }
}

// whatever the failure hooks raise is dropped, so the retry and fallback logic sees the attempt's own error
async fn failed(hooks: &SdkHooks, request: &RequestMap, error: DispatchError) -> DispatchError {
    let message = error.to_string();
    let named = if let DispatchError::Rejected { status, .. } = &error {
        status_class(*status, &message)
    } else {
        None
    };
    let class = named.unwrap_or_else(|| plain_error(&message));
    failure_deployment_hook(&hooks.deployment, request, &class, CALL_TYPE).await;
    error
}

async fn answered(
    hooks: &SdkHooks,
    request: &RequestMap,
    created: ResponsesResult,
) -> Result<ResponsesResult, SuccessHookError> {
    match created {
        Created::Responses(mut stamped) => {
            let response: Json = transcode(&stamped.response)?;
            let hooked =
                success_deployment_hook(&hooks.deployment, request, &response, CALL_TYPE).await?;
            stamped.response = transcode(&hooked)?;
            Ok(Created::Responses(stamped))
        }
        Created::Raw(raw) => {
            let response: Json = serde_json::from_str(raw.get())?;
            let hooked =
                success_deployment_hook(&hooks.deployment, request, &response, CALL_TYPE).await?;
            Ok(Created::Raw(to_raw_value(&hooked)?))
        }
        // a stream returns before the wrapper's success hook; the gateway's chat bridge answers a complete reply as Responses (chat.rs bridge_answer), so Chat never comes here
        kept @ (Created::Live(_) | Created::Synthetic(_) | Created::Chat(_)) => Ok(kept),
    }
}
