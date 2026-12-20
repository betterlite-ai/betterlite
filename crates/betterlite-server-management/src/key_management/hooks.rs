use betterlite_pyhost::json_values::{JsonObject, JsonValue};

use crate::key_policy_fields::hooks::{DEFAULT_DENIAL, HookPolicyError};
use crate::python_hooks::slots::LoadedHook;
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::key_fields::request::GenerateKeyRequest;

pub const GENERATE_NOT_COROUTINE: &str = "user_custom_key_generate must be a coroutine";

// LiteLLM awaits user_custom_key_generate(data) once before any team work; only a falsey decision denies.
pub async fn enforce_key_generate_hook(
    hook: Option<&LoadedHook>,
    data: &GenerateKeyRequest,
) -> Result<(), HookPolicyError> {
    let Some(loaded) = hook else {
        return Ok(());
    };
    let handle = loaded
        .object
        .loaded
        .handle(&loaded.host)
        .map_err(Box::new)?;
    if !handle.is_async {
        return Err(HookPolicyError::NotCoroutine {
            message: GENERATE_NOT_COROUTINE,
        });
    }
    let argument = serde_json::to_value(data.project()?.resolved)
        .map_err(|source| HookPolicyError::Decode(DecodeError::Document(source)))?;
    let result = loaded
        .call(vec![argument], JsonObject::new())
        .await
        .map_err(Box::new)?;
    let JsonValue::Object(fields) = &result else {
        return Err(HookPolicyError::ResultNotAnObject);
    };
    let decision = match fields.get("decision") {
        None | Some(JsonValue::Null) => true,
        Some(JsonValue::Bool(flag)) => *flag,
        Some(_) => return Err(HookPolicyError::DecisionNotBool { field: "decision" }),
    };
    if decision {
        return Ok(());
    }
    let message = match fields.get("message") {
        None | Some(JsonValue::Null) => DEFAULT_DENIAL.to_owned(),
        Some(JsonValue::String(text)) => text.clone(),
        Some(_) => return Err(HookPolicyError::MessageNotString { field: "message" }),
    };
    Err(HookPolicyError::Denied { message })
}
