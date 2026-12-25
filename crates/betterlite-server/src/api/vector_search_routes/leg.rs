use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_store_search::error::raised_class;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_wrapper::error::plain_error;

use super::processing::invoke;
use super::registry::Stores;
use super::sdk::{Arguments, InvokeError};
use crate::pre_call::route_type::RouteType;
use crate::state::ServerState;

// litellm.vector_stores.asearch or acreate as a step of another call: the routes' stores and transport, logged on the caller's record
pub(crate) async fn sdk_leg(
    server: &ServerState,
    stores: &Stores,
    route: RouteType,
    arguments: JsonValue,
    logging: &mut LoggingState,
) -> Result<Json, ErrorClass> {
    let (args, provider) = leg_arguments(arguments)?;
    match Box::pin(invoke(server, stores, route, args, logging)).await {
        Ok(body) => Ok(body),
        Err(InvokeError::Sdk(error)) => {
            Err(raised_class(&error, &server.executor.redactor, &provider))
        }
        Err(
            failure @ (InvokeError::Policy(_)
            | InvokeError::Transport(_)
            | InvokeError::Deadline(_)
            | InvokeError::Closed(_)
            | InvokeError::Worker(_)),
        ) => Err(plain_error(&failure.to_string())),
    }
}

// the arguments the SDK call reads and the provider they name; a field of the wrong type is the BadRequest the call raises
pub(super) fn leg_arguments(arguments: JsonValue) -> Result<(Arguments, String), ErrorClass> {
    let provider = arguments
        .get("custom_llm_provider")
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .to_owned();
    let args = serde_json::from_value(arguments).map_err(|error| {
        let details = ResponseDetails::for_provider(error.to_string(), None, &provider);
        ErrorClass::BadRequest(Box::new(details))
    })?;
    Ok((args, provider))
}
