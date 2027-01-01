use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::error::plain_error;

use super::{
    ProviderBody, ProviderOperation, ProviderOutcome, ResponsesProcessor, ServerProcessor,
};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::llm_api_exception::convert::RouteCallError;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::responses_read_executors::route::route_request;
use crate::app::inference::router_routing::failure::class_failure;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;

#[async_trait]
impl ResponsesProcessor for ServerProcessor {
    async fn invoke(
        &self,
        operation: ProviderOperation,
        data: JsonMap,
        auth: &UserAPIKeyAuth,
        logging: &Arc<Mutex<LoggingState>>,
    ) -> Result<ProviderOutcome, LlmApiFailure> {
        let route_type = <&'static str>::from(operation.route_type());
        let admin = auth_is_proxy_admin(auth);
        // common_processing_pre_call_logic's litellm_logging_obj rides into the call
        let routed = route_request(&self.state, route_type, data, admin, Some(logging)).await;
        routed
            .and_then(|outcome| provider_outcome(operation, outcome))
            .map_err(|error| LlmApiFailure::from(RouteCallError { route_type, error }))
    }
}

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
