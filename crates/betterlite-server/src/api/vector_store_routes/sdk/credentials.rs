use std::collections::BTreeMap;

use super::{Action, Arguments, Failure};
use betterlite_config::credentials::{CredentialValue, CredentialValues};
use betterlite_db::budget_permission_rows::JsonData;
use secrecy::SecretString;
use serde::de::DeserializeOwned;

mod tests;

pub(super) fn fill_defaults(
    arguments: &mut Arguments,
    values: &mut CredentialValues,
    action: Action,
) -> Result<(), Failure> {
    fill_secrets(arguments, values)?;
    fill(&mut arguments.api_base, values, "api_base")?;
    fill(
        &mut arguments.custom_llm_provider,
        values,
        "custom_llm_provider",
    )?;
    fill(&mut arguments.ssl_verify, values, "ssl_verify")?;
    fill(&mut arguments.timeout, values, "timeout")?;
    if matches!(action, Action::List) {
        fill(&mut arguments.after, values, "after")?;
        fill(&mut arguments.before, values, "before")?;
        fill(&mut arguments.limit, values, "limit")?;
        fill(&mut arguments.order, values, "order")?;
    } else {
        fill(&mut arguments.vector_store_id, values, "vector_store_id")?;
    }
    Ok(())
}

fn fill_secrets(arguments: &mut Arguments, values: &mut CredentialValues) -> Result<(), Failure> {
    let mut take = |field: &str| {
        values
            .0
            .remove(field)
            .filter(|value| !matches!(value, CredentialValue::Null))
    };
    if arguments.api_key.is_none()
        && let Some(key) = take("api_key")
    {
        arguments.api_key = Some(secret(&key, "api_key")?);
    }
    if arguments.extra_headers.is_none()
        && let Some(value) = take("extra_headers")
    {
        let CredentialValue::Object(entries) = value else {
            return Err(Failure::Expected("extra_headers", "a string map"));
        };
        let mut headers = BTreeMap::new();
        for (name, entry) in entries {
            headers.insert(name, secret(&entry, "extra_headers")?);
        }
        arguments.extra_headers = Some(headers);
    }
    Ok(())
}

fn secret(value: &CredentialValue, field: &'static str) -> Result<SecretString, Failure> {
    if matches!(value, CredentialValue::Text(_))
        && let JsonData::String(text) = value.expose_json()
    {
        return Ok(SecretString::from(text));
    }
    Err(Failure::Expected(field, "a string"))
}

fn fill<T>(target: &mut Option<T>, values: &CredentialValues, field: &str) -> Result<(), Failure>
where
    T: DeserializeOwned,
{
    if target.is_none()
        && let Some(value) = values.0.get(field)
    {
        *target = serde_json::to_value(value.expose_json())
            .and_then(serde_json::from_value)
            .map_err(|source| Failure::InvalidField {
                field: field.to_owned(),
                source,
            })?;
    }
    Ok(())
}
