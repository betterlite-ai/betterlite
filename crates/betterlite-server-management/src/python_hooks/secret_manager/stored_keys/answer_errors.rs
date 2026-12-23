use betterlite_pyhost::json_values::JsonValue;
use betterlite_secret_managers::custom_interface::{
    CustomOperationFailure, CustomSecretError, CustomSecretOperation,
};

pub(super) fn invalid_answer(
    operation: CustomSecretOperation,
    method: &str,
    answer: &JsonValue,
    expected: &str,
) -> CustomSecretError {
    let type_name = if answer.is_null() {
        "NoneType"
    } else if answer.is_boolean() {
        "bool"
    } else if answer.is_string() {
        "str"
    } else if answer.is_array() {
        "list"
    } else if answer.is_object() {
        "dict"
    } else if answer.is_i64() || answer.is_u64() {
        "int"
    } else {
        "float"
    };
    CustomSecretError::Operation(CustomOperationFailure {
        operation,
        exception_type: String::from("TypeError"),
        message: format!("{method} returned {type_name}, expected {expected}"),
    })
}
