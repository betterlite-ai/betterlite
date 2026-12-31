use betterlite_error::error::ErrorClass;
use betterlite_error::facts::ProviderErrorFacts;
use betterlite_error::status::status_error_class;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::hooks::{
    failure_deployment_hook, pre_call_deployment_hook, success_deployment_hook,
};
use betterlite_sdk::call_wrapper::error::plain_error;

use super::{SdkHooks, direct};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_routing::failure::class_failure;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;

// litellm.anthropic_messages' name, the call type its client wrapper hands every deployment hook
pub const CALL_TYPE: &str = "anthropic_messages";

// The wrapper's step before the send: the request the deployment hooks leave is the one the attempt sends
pub async fn pre_call(hooks: &SdkHooks, data: JsonMap) -> Result<RequestMap, MessagesCallError> {
    let request: RequestMap = converted(data).map_err(|class| class_failure(&class))?;
    pre_call_deployment_hook(&hooks.deployment, &request, CALL_TYPE)
        .await
        .map_err(|error| class_failure(&plain_error(&error.to_string())))
}

// The wrapper's exits: a failed send runs the failure hooks and keeps its own error, a message runs the success hooks
pub async fn settle(
    hooks: &SdkHooks,
    request: &RequestMap,
    sent: Result<MessagesOutcome, MessagesCallError>,
) -> Result<MessagesOutcome, MessagesCallError> {
    let completed = match sent {
        Ok(outcome) if !hooks.agentic.is_empty() => {
            direct::continued(hooks, request, outcome).await
        }
        other => other,
    };
    match completed {
        Err(error) => {
            let message = error.to_string();
            let class =
                status_class(error.status(), &message).unwrap_or_else(|| plain_error(&message));
            failure_deployment_hook(&hooks.deployment, request, &class, CALL_TYPE).await;
            Err(error)
        }
        Ok(MessagesOutcome::Message { body, hidden }) => {
            let response: Json = converted(body).map_err(|class| class_failure(&class))?;
            let hooked = success_deployment_hook(&hooks.deployment, request, &response, CALL_TYPE)
                .await
                .map_err(|error| class_failure(&plain_error(&error.to_string())))?;
            Ok(MessagesOutcome::Message {
                body: converted(hooked).map_err(|class| class_failure(&class))?,
                hidden,
            })
        }
        // the wrapper returns a stream before its success hook runs, and a converted stream's fake stream is B2414's
        Ok(stream @ MessagesOutcome::Stream { .. }) => Ok(stream),
    }
}

// _map_exception_by_status names the class a provider status raises; a status below 400 names none
#[must_use]
pub fn status_class(status: u16, message: &str) -> Option<ErrorClass> {
    let facts = ProviderErrorFacts {
        status_code: Some(status),
        status_code_is_synthesized: false,
        message: None,
        body: None,
        headers: None,
        response: None,
        litellm_response_headers: None,
        request: None,
    };
    status_error_class(&facts, message, "", None, None)
}
