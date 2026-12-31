use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::error::plain_error;

use super::{
    ProviderBody, ProviderOperation, ProviderOutcome, ResponsesProcessor, ServerProcessor,
};
use crate::api::llm_api_exception::convert::RouteCallError;
use crate::api::llm_api_exception::{FailureCall, LlmApiFailure, handle_llm_api_exception};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::responses_read_executors::route::route_request;
use crate::app::inference::router_routing::failure::class_failure;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;

const VERSION: &str = env!("CARGO_PKG_VERSION");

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
        // common_processing_pre_call_logic's litellm_logging_obj rides into the call
        let shared = Arc::new(Mutex::new(logging));
        let routed =
            route_request(&self.state, route_type, data.clone(), admin, Some(&shared)).await;
        match routed.and_then(|outcome| provider_outcome(operation, outcome)) {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                let failure = LlmApiFailure::from(RouteCallError { route_type, error });
                Err(Box::new(self.failed(failure, data, auth).await))
            }
        }
    }
}

impl ServerProcessor {
    // _handle_llm_api_exception over self.data, the call id and no logging object
    async fn failed(
        &self,
        failure: LlmApiFailure,
        data: JsonMap,
        auth: &UserAPIKeyAuth,
    ) -> Response {
        let state = &self.state;
        let call_id = data
            .get("litellm_call_id")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let call = FailureCall {
            key: auth,
            data,
            call_id: call_id.as_deref(),
            model_id: None,
            version: Some(VERSION),
            redactor: &state.redactor,
            notices: &state.proxy_diagnostics.notices,
            timing: state.config.sections.detailed_timing,
            logging: None,
        };
        let sections = &state.config.sections;
        handle_llm_api_exception(failure, call, &state.shared.proxy_logging)
            .await
            .response(sections.error_body_call_id.include_call_id_in_error_body)
    }
}

// the route's answer: the response, the delete result or the item list the router's call returned, with its hidden params
fn provider_outcome(
    operation: ProviderOperation,
    outcome: MessagesOutcome,
) -> Result<ProviderOutcome, MessagesCallError> {
    let MessagesOutcome::Message { body, hidden } = outcome else {
        return Err(class_failure(&plain_error(
            "the responses read answered a stream",
        )));
    };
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
    Ok(ProviderOutcome {
        body: parsed.map_err(|class| class_failure(&class))?,
        model_id: text("model_id"),
        api_base: text("api_base"),
        hidden,
    })
}
