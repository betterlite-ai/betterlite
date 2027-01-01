use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_id_security::error::ResponsesIdSecurityError;
use betterlite_logging::logging_failure::FailureClock as _;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::error::plain_error;

use super::{
    ProviderBody, ProviderOperation, ProviderOutcome, ResponsesProcessor, ServerProcessor,
};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::llm_api_exception::convert::RouteCallError;
use crate::api::responses_read_routes::error::internal;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::responses_read_executors::route::route_request;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_routing::failure::class_failure;
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;
use crate::pre_call::failure::PreCallError;

#[async_trait]
impl ResponsesProcessor for ServerProcessor {
    async fn invoke(
        &self,
        operation: ProviderOperation,
        mut data: JsonMap,
        auth: &UserAPIKeyAuth,
        logging: LoggingState,
    ) -> Result<ProviderOutcome, Box<Response>> {
        // common_processing_pre_call_logic always sets data["model"], so a read the body names no model for routes with None
        data.entry(String::from("model")).or_insert(JsonValue::Null);
        let route_type = <&'static str>::from(operation.route_type());
        let admin = auth_is_proxy_admin(auth);
        let success = SuccessExit::for_server(&self.state)
            .map_err(|error| Box::new(internal(&error.to_string())))?;
        // common_processing_pre_call_logic's litellm_logging_obj rides into the call
        let shared = Arc::new(Mutex::new(logging));
        let routed =
            route_request(&self.state, route_type, data.clone(), admin, Some(&shared)).await;
        match routed.and_then(|outcome| provider_outcome(operation, outcome)) {
            Ok((outcome, result)) => {
                // no post-call hook runs on these routes, so the read logs as soon as it answered
                if let Ok(calls) = router_calls(&self.state) {
                    let answered_at = calls.realtime_failure.runtime.clock.now();
                    let reply = FullReply {
                        result,
                        answered_at,
                    };
                    success.log_full_reply(&shared, reply);
                }
                Ok(outcome)
            }
            Err(error) => {
                let failure = LlmApiFailure::from(RouteCallError { route_type, error });
                Err(Box::new(
                    self.failed(failure, data, auth, Some(&shared)).await,
                ))
            }
        }
    }

    async fn rejected(&self, error: PreCallError, auth: &UserAPIKeyAuth) -> Response {
        let failure = LlmApiFailure::from(error.failure);
        self.failed(failure, error.data, auth, None).await
    }

    async fn denied(
        &self,
        error: ResponsesIdSecurityError,
        data: JsonMap,
        auth: &UserAPIKeyAuth,
        logging: LoggingState,
    ) -> Response {
        let shared = Arc::new(Mutex::new(logging));
        let failure =
            LlmApiFailure::from((error.status_code(), JsonValue::String(error.to_string())));
        self.failed(failure, data, auth, Some(&shared)).await
    }
}

fn provider_outcome(
    operation: ProviderOperation,
    outcome: MessagesOutcome,
) -> Result<(ProviderOutcome, SuccessResult), MessagesCallError> {
    let MessagesOutcome::Message { body, hidden } = outcome else {
        return Err(class_failure(&plain_error(
            "the responses read answered a stream",
        )));
    };
    let result = logged_result(operation, &body, &hidden)?;
    let parsed = match operation {
        ProviderOperation::Get | ProviderOperation::Cancel => {
            converted(body).map(|response| ProviderBody::Response(Box::new(response)))
        }
        ProviderOperation::Delete => converted(body).map(ProviderBody::Delete),
        ProviderOperation::InputItems => converted(body).map(ProviderBody::InputItems),
    };
    let text = |name: &str| {
        hidden
            .get(name)
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let provided = ProviderOutcome {
        body: parsed.map_err(|class| class_failure(&class))?,
        model_id: text("model_id"),
        api_base: text("api_base"),
        hidden,
    };
    Ok((provided, result))
}

// the read's own answer: a ResponsesAPIResponse is a typed result, an item page a dict, and a DeleteResponseResult a model the success helper builds no payload for
fn logged_result(
    operation: ProviderOperation,
    body: &JsonMap,
    hidden: &JsonMap,
) -> Result<SuccessResult, MessagesCallError> {
    match operation {
        ProviderOperation::Get | ProviderOperation::Cancel => {
            let mut typed = body.clone();
            typed.insert(
                String::from("_hidden_params"),
                JsonValue::Object(hidden.clone()),
            );
            let response = converted(typed).map_err(|class| class_failure(&class))?;
            Ok(SuccessResult::Typed(response))
        }
        ProviderOperation::InputItems => {
            let page = converted(body).map_err(|class| class_failure(&class))?;
            Ok(SuccessResult::Other(page))
        }
        ProviderOperation::Delete => Ok(SuccessResult::Other(Json::Null)),
    }
}
