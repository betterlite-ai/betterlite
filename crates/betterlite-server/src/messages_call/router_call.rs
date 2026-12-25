use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::outcome::{MessagesOutcome, MessagesRouting};
use super::plan::MessagesRouteInput;
use super::{CallFailure, MessagesCallError};

pub(super) async fn call_router(
    routing: &dyn MessagesRouting,
    mut data: JsonMap,
    input: &MessagesRouteInput,
    specific_deployment: bool,
    logging: Option<&Arc<Mutex<LoggingState>>>,
) -> Result<MessagesOutcome, MessagesCallError> {
    if !input.has_api_key_or_base.0
        && !input.has_override.0
        && let Some(team_id) = input.team_id.as_deref()
        && let Some(mapped) = routing.map_team_model(input.model.as_deref(), team_id)
    {
        data.insert("model".to_owned(), JsonValue::String(mapped));
    }
    routing
        .route_call(data, specific_deployment, logging.cloned())
        .await
}

pub(super) fn routing_missing() -> MessagesCallError {
    MessagesCallError::Call(Box::new(CallFailure {
        status: None,
        message: "the route chose the router, but the request carries no routing port".to_owned(),
        error_type: None,
        param: None,
        headers: BTreeMap::new(),
        timeout: None,
        cooldown: None,
        provider_headers: None,
    }))
}
