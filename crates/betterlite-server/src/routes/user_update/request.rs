use axum::response::Response;
use betterlite_server_management::proxy_request_contracts::user::UpdateUserRequest;

use crate::routes::customer_validation::{contract_message, decode_json, validation_error};

const DICTIONARY_MESSAGE: &str =
    "Input should be a valid dictionary or object to extract fields from";

// FastAPI parses the body, rejects a non-object with model_attributes_type, then reports the model's own value errors.
#[cfg_attr(test, mutants::skip)]
pub(super) fn decode(body: &[u8]) -> Result<UpdateUserRequest, Box<Response>> {
    let value = decode_json(body)?;
    if !value.is_object() {
        return Err(Box::new(validation_error(
            "model_attributes_type",
            String::from(DICTIONARY_MESSAGE),
        )));
    }
    UpdateUserRequest::from_value(&value).map_err(|error| {
        Box::new(validation_error(
            "value_error",
            format!("Value error, {}", contract_message(error)),
        ))
    })
}
