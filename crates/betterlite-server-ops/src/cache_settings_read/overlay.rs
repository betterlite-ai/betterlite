use betterlite_env::flag;
use betterlite_redis::redis_connection_settings::secret_reads::ENVIRONMENT_KWARGS;
use betterlite_secret_managers::secret_lookup::SecretValue;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::ExposeSecret as _;
use serde_json::{Map, Value};

use super::fields::catalog;

mod tests;

// The catalog fields of Boolean type; a REDIS_ text for one reads as a bool, the rest stay raw strings.
const BOOLEAN_FIELDS: [&str; 4] = [
    "aws_iam_auth",
    "aws_iam_serverless",
    "ssl",
    "ssl_check_hostname",
];

// _redis_kwargs_from_environment asks get_secret for every REDIS_ mapping name on each request and keeps the catalog's kwargs; stored keys win, even a null one.
pub async fn overlay_environment(
    stored: &Map<String, Value>,
    secrets: &LiveSecrets,
) -> Result<Map<String, Value>, SecretLookupError> {
    let fields = catalog();
    let mut effective = Map::new();
    for kwarg in ENVIRONMENT_KWARGS {
        let name = format!("REDIS_{}", kwarg.to_uppercase());
        let snapshot = secrets.environment.lock().await.clone();
        let answer = secrets.lookup.get_secret(&snapshot, &name, None).await?;
        if !fields.iter().any(|field| field.field_name == kwarg) {
            continue;
        }
        if let Some(value) = answer.and_then(|found| field_value(&name, kwarg, &found)) {
            effective.insert(kwarg.to_owned(), value);
        }
    }
    if effective.is_empty() {
        return Ok(stored.clone());
    }
    for (key, value) in stored {
        effective.insert(key.clone(), value.clone());
    }
    if !effective.contains_key("type") {
        effective.insert("type".to_owned(), Value::String("redis".to_owned()));
    }
    Ok(effective)
}

// get_secret's bool stays a JSON bool; a text follows docs/compatibility.md: blank adds nothing and the four flag fields take the shared parser
fn field_value(name: &str, kwarg: &str, answer: &SecretValue) -> Option<Value> {
    let text = match answer {
        SecretValue::Bool(flag_value) => return Some(Value::Bool(*flag_value)),
        SecretValue::Text(secret) => secret.expose_secret(),
    };
    if text.trim().is_empty() {
        return None;
    }
    Some(match flag(name, text) {
        Ok(Some(parsed)) if BOOLEAN_FIELDS.contains(&kwarg) => Value::Bool(parsed),
        Ok(Some(_) | None) | Err(_) => Value::String(text.to_owned()),
    })
}
