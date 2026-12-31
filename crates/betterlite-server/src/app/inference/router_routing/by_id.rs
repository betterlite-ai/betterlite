use betterlite_core::api::response_id_codecs::response::get_model_id_from_response_id;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_sdk::router_completion::types::AttemptScope;

// RouterCallTypes::call for a by-id read binds no logging handle, so this runs its ResponsesById steps on the caller's: the model the id encodes, then the generic call with fallbacks that hands every attempt the handle
pub(super) async fn by_id_read(
    call_types: &RouterCallTypes,
    call_type: &str,
    mut args: RequestMap,
    scope: &AttemptScope,
) -> Result<GenericOutcome, GenericError> {
    // the table takes custom_llm_provider and client off the arguments and binds neither back for a by-id read
    let provider = args.shift_remove("custom_llm_provider");
    if !matches!(provider, None | Some(Json::Null | Json::Text(_))) {
        return Err(GenericError::from(FailureCause::Argument {
            key: String::from("custom_llm_provider"),
            expected: "a string",
        }));
    }
    args.shift_remove("client");
    let executor = call_types.executors.executor(call_type)?;
    let model = match args.get("response_id") {
        None | Some(Json::Null) => None,
        Some(Json::Text(id)) => get_model_id_from_response_id(Some(id)),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(GenericError::from(FailureCause::Argument {
                key: String::from("response_id"),
                expected: "a string",
            }));
        }
    };
    if let Some(encoded) = model {
        args.insert(String::from("model"), Json::Text(encoded));
    }
    let request = GenericRequest {
        call_type: call_type.to_owned(),
        args,
        logging: scope.logging.clone(),
        caller: None,
    };
    call_types.generic.routed(request, executor, false).await
}
