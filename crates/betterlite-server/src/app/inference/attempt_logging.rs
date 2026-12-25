mod tests;

use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_state::updates::update_environment_variables;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::function_setup::environment::setup_environment;
use betterlite_sdk::call_wrapper::error::{field_error, plain_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;

// main.py's update_environment_variables on the passed logging object, with the model_info and api_base the router wrote
pub(crate) fn stamp(handle: &LoggingHandle, request: &RequestMap) -> Result<(), ErrorClass> {
    let Some(Json::Text(model)) = request.get("model") else {
        return Err(field_error("model", "a string").class);
    };
    let mut environment = setup_environment(model.clone(), request);
    for key in ["model_info", "api_base"] {
        if let Some(value) = request.get(key) {
            environment
                .litellm_params
                .insert(key.to_owned(), value.clone());
        }
    }
    let mut state = handle
        .state
        .lock()
        .map_err(|poisoned| plain_error(&poisoned.to_string()))?;
    update_environment_variables(&mut state, &environment.litellm_params, environment.update)
        .map_err(|error| plain_error(&error.to_string()))
}
