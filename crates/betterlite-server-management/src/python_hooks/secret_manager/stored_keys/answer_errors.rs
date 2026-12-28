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
    let type_name = match answer {
        JsonValue::Null => "NoneType",
        JsonValue::Bool(_) => "bool",
        JsonValue::Number(number) if number.is_f64() => "float",
        JsonValue::Number(_) => "int",
        JsonValue::String(_) => "str",
        JsonValue::Array(_) => "list",
        JsonValue::Object(_) => "dict",
    };
    CustomSecretError::Operation(CustomOperationFailure {
        operation,
        exception_type: String::from("TypeError"),
        message: format!("{method} returned {type_name}, expected {expected}"),
    })
}
