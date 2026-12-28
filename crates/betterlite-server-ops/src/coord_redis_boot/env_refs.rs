use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::{SecretValue, text_to_bool};
use secrecy::{ExposeSecret as _, SecretString};
use serde::de::Error as _;

use super::error::CoordRedisError;
use super::settings::CoordinationRedisBlock;
use betterlite_server_management::proxy_request_contracts::ContractError;
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;

const OS_ENVIRON_PREFIX: &str = "os.environ/";

// The UI attribution port still uses the config overlay's worker pool.
#[async_trait]
pub trait CoordSecretLookup: Send + Sync {
    async fn get_secret(
        &self,
        env: &BTreeMap<String, String>,
        name: &str,
    ) -> Result<Option<SecretValue>, CoordRedisError>;
}

// A deployment with no secret manager wired reads references from its environment alone, as the oracle's process does.
pub struct EnvironmentSecrets;

#[async_trait]
impl CoordSecretLookup for EnvironmentSecrets {
    async fn get_secret(
        &self,
        env: &BTreeMap<String, String>,
        name: &str,
    ) -> Result<Option<SecretValue>, CoordRedisError> {
        let stripped = name.strip_prefix(OS_ENVIRON_PREFIX).unwrap_or(name);
        Ok(env.get(stripped).map(|text| {
            text_to_bool(text).map_or_else(
                || SecretValue::Text(SecretString::from(text.as_str())),
                SecretValue::Bool,
            )
        }))
    }
}

pub struct ResolveContext<'sources> {
    pub secrets: &'sources dyn CoordSecretLookup,
    pub env: &'sources BTreeMap<String, String>,
}

#[derive(Clone, Copy)]
pub enum ReferenceRead<'secrets> {
    Secret(&'secrets LiveSecrets),
    SecretStr(&'secrets LiveSecrets),
}

#[async_trait]
pub trait ReferenceSource: Sync {
    async fn read(&self, name: &str) -> Result<Option<SecretValue>, CoordRedisError>;
}

#[async_trait]
impl ReferenceSource for ReferenceRead<'_> {
    async fn read(&self, name: &str) -> Result<Option<SecretValue>, CoordRedisError> {
        match self {
            Self::Secret(secrets) => Ok(secrets.secret(name).await?),
            Self::SecretStr(secrets) => Ok(secrets.secret_str(name).await?.map(SecretValue::Text)),
        }
    }
}

// B1653 and B8377 supply an environment-only oracle context.
#[async_trait]
impl ReferenceSource for ResolveContext<'_> {
    async fn read(&self, name: &str) -> Result<Option<SecretValue>, CoordRedisError> {
        self.secrets.get_secret(self.env, name).await
    }
}

// A credential moves straight into its SecretString field, so no JSON value holds one.
pub async fn resolve_params(
    block: &CoordinationRedisBlock,
    secrets: &dyn ReferenceSource,
) -> Result<CoordinationRedisParams, CoordRedisError> {
    if !block.value.is_object() {
        return Err(CoordRedisError::NotMapping);
    }
    let mut resolved = block.value.clone();
    let password = take_secret(&mut resolved, "password", secrets).await?;
    let url = take_secret(&mut resolved, "url", secrets).await?;
    let sentinel_password = take_secret(&mut resolved, "sentinel_password", secrets).await?;
    resolve_refs(&mut resolved, secrets).await?;
    let mut params = CoordinationRedisParams::from_value(&resolved)?;
    params.password = password;
    params.url = url;
    params.sentinel_password = sentinel_password;
    Ok(params)
}

// The three fields litellm declares as a secret: their resolved text never becomes an ordinary JSON string.
async fn take_secret(
    block: &mut JsonValue,
    name: &str,
    secrets: &dyn ReferenceSource,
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
    match secrets.read(text).await? {
        None => Ok(None),
        Some(SecretValue::Text(secret)) => Ok(Some(secret)),
        Some(SecretValue::Bool(_)) => Err(not_text_source(name, "expected a string")),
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
    secrets: &dyn ReferenceSource,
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
        let secret = secrets.read(reference).await?;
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
