use std::collections::BTreeMap;

use super::{Action, Arguments, Failure};
use crate::credentials::registry::CredentialRegistry;
use betterlite_config::credentials::{CredentialValue, CredentialValues};
use betterlite_db::budget_permission_rows::JsonData;
use secrecy::SecretString;
use serde::de::DeserializeOwned;

mod tests;

impl Arguments {
    // Bind only SDK inputs. Credential values must never spill into the logged kwargs.
    pub(super) fn fill_credentials(
        &mut self,
        registry: &CredentialRegistry,
        action: Action,
    ) -> Result<(), Failure> {
        let Some(name) = self.litellm_credential_name.as_deref() else {
            return Ok(());
        };
        if matches!(action, Action::Update) {
            return Ok(());
        }
        let Some(mut item) = registry.find_credential(name) else {
            tracing::warn!(
                "litellm_credential_name={name} matched none of the {} loaded credentials; the request runs without it",
                registry.credential_list().len()
            );
            return Ok(());
        };
        let values = &mut item.credential_values;
        self.fill_secrets(values)?;
        fill(&mut self.api_base, values, "api_base")?;
        fill(&mut self.custom_llm_provider, values, "custom_llm_provider")?;
        fill(&mut self.ssl_verify, values, "ssl_verify")?;
        fill(&mut self.timeout, values, "timeout")?;
        if matches!(action, Action::List) {
            fill(&mut self.after, values, "after")?;
            fill(&mut self.before, values, "before")?;
            fill(&mut self.limit, values, "limit")?;
            fill(&mut self.order, values, "order")?;
        } else {
            fill(&mut self.vector_store_id, values, "vector_store_id")?;
        }
        Ok(())
    }

    fn fill_secrets(&mut self, values: &mut CredentialValues) -> Result<(), Failure> {
        let mut take = |field: &str| {
            values
                .0
                .remove(field)
                .filter(|value| !matches!(value, CredentialValue::Null))
        };
        if self.api_key.is_none()
            && let Some(key) = take("api_key")
        {
            self.api_key = Some(secret(&key, "api_key")?);
        }
        if self.extra_headers.is_none()
            && let Some(value) = take("extra_headers")
        {
            let CredentialValue::Object(entries) = value else {
                return Err(Failure::Expected("extra_headers", "a string map"));
            };
            let mut headers = BTreeMap::new();
            for (name, entry) in entries {
                headers.insert(name, secret(&entry, "extra_headers")?);
            }
            self.extra_headers = Some(headers);
        }
        Ok(())
    }
}

fn secret(value: &CredentialValue, field: &'static str) -> Result<SecretString, Failure> {
    if matches!(value, CredentialValue::Text(_))
        && let JsonData::String(text) = value.expose_json()
    {
        return Ok(SecretString::from(text));
    }
    Err(Failure::Expected(field, "a string"))
}

fn fill<T: DeserializeOwned>(
    target: &mut Option<T>,
    values: &CredentialValues,
    field: &str,
) -> Result<(), Failure> {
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
