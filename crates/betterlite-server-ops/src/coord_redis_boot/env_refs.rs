use betterlite_config::sections::settings::JsonValue;
use betterlite_secret_managers::secret_lookup::SecretValue;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use serde::de::Error as _;

use super::error::CoordRedisError;
use super::settings::CoordinationRedisBlock;
use betterlite_server_management::proxy_request_contracts::ContractError;
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;

const OS_ENVIRON_PREFIX: &str = "os.environ/";

// startup resolves a reference with get_secret and the routes with get_secret_str, so a boolean answer differs between them
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReferenceRead {
    Secret,
    SecretStr,
}

// Resolves the block and validates it; a credential moves straight into its SecretString field, so no JSON value holds one.
pub async fn resolve_params(
    block: &CoordinationRedisBlock,
    secrets: &LiveSecrets,
    reads: ReferenceRead,
) -> Result<CoordinationRedisParams, CoordRedisError> {
    if !block.value.is_object() {
        return Err(CoordRedisError::NotMapping);
    }
    let mut resolved = block.value.clone();
    let password = take_secret(&mut resolved, "password", secrets, reads).await?;
    let url = take_secret(&mut resolved, "url", secrets, reads).await?;
    let sentinel_password = take_secret(&mut resolved, "sentinel_password", secrets, reads).await?;
    resolve_refs(&mut resolved, secrets, reads).await?;
    let mut params = CoordinationRedisParams::from_value(&resolved)?;
    params.password = password;
    params.url = url;
    params.sentinel_password = sentinel_password;
    Ok(params)
}

// the lookup strips os.environ/ itself, so the reference goes to it whole; get_secret_str keeps an empty text and drops a bool
async fn read_reference(
    secrets: &LiveSecrets,
    reference: &str,
    reads: ReferenceRead,
) -> Result<Option<SecretValue>, CoordRedisError> {
    let answer = secrets.secret(reference).await?;
    Ok(match (reads, answer) {
        (ReferenceRead::SecretStr, Some(SecretValue::Bool(_))) => None,
        (_, kept) => kept,
    })
}

// The three fields litellm declares as a secret: their resolved text never becomes an ordinary JSON string.
async fn take_secret(
    block: &mut JsonValue,
    name: &str,
    secrets: &LiveSecrets,
    reads: ReferenceRead,
) -> Result<Option<SecretString>, CoordRedisError> {
    let JsonValue::Object(fields) = block else {
        return Ok(None);
    };
    let Some(value) = fields.remove(name) else {
        return Ok(None);
    };
    let JsonValue::String(text) = &value else {
        return secret_value(name, &value);
    };
    if !text.starts_with(OS_ENVIRON_PREFIX) {
        return secret_value(name, &value);
    }
    match read_reference(secrets, text, reads).await? {
        None => Ok(None),
        Some(SecretValue::Text(secret)) => Ok(Some(secret)),
        Some(SecretValue::Bool(flag)) => Err(not_text_source(
            name,
            &format!("invalid type: {flag}, expected a string"),
        )),
    }
}

fn secret_value(name: &str, value: &JsonValue) -> Result<Option<SecretString>, CoordRedisError> {
    serde_json::from_value(value.clone())
        .map_err(|source| not_text_source(name, &source.to_string()))
}

fn not_text_source(name: &str, message: &str) -> CoordRedisError {
    CoordRedisError::Params(ContractError::from(serde_json::Error::custom(format!(
        "{name}: {message}"
    ))))
}

// A value without an "os.environ/" prefix is left alone, even when it looks like a reference.
async fn resolve_refs(
    block: &mut JsonValue,
    secrets: &LiveSecrets,
    reads: ReferenceRead,
) -> Result<(), CoordRedisError> {
    let JsonValue::Object(fields) = block else {
        return Ok(());
    };
    let mut changes = Vec::new();
    for (field, value) in fields.iter() {
        let JsonValue::String(reference) = value else {
            continue;
        };
        if !reference.starts_with(OS_ENVIRON_PREFIX) {
            continue;
        }
        let secret = read_reference(secrets, reference, reads).await?;
        changes.push((field.clone(), reference_value(field, reference, secret)?));
    }
    for (field, value) in changes {
        fields.insert(field, value);
    }
    Ok(())
}

fn reference_value(
    field: &str,
    reference: &str,
    secret: Option<SecretValue>,
) -> Result<JsonValue, CoordRedisError> {
    match secret {
        None => Ok(JsonValue::Null),
        Some(SecretValue::Bool(flag)) => Ok(JsonValue::Bool(flag)),
        Some(SecretValue::Text(text)) => typed_text(field, reference, text.expose_secret()),
    }
}

// get_secret returns text for anything but "true"/"false", so the model's own field type decides the rest.
fn typed_text(field: &str, reference: &str, text: &str) -> Result<JsonValue, CoordRedisError> {
    let name = reference
        .strip_prefix(OS_ENVIRON_PREFIX)
        .unwrap_or(reference);
    match field {
        "port" => {
            let port = betterlite_env::number::<i64>(name, text)?;
            Ok(port.map_or(JsonValue::Null, |value| {
                JsonValue::Number(serde_json::Number::from(value))
            }))
        }
        "ssl" | "aws_iam_auth" | "aws_iam_serverless" => {
            let flag = betterlite_env::flag(name, text)?;
            Ok(flag.map_or(JsonValue::Null, JsonValue::Bool))
        }
        _ => Ok(JsonValue::String(text.to_owned())),
    }
}
