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
        let Some(item) = registry.find_credential(name) else {
            tracing::warn!(
                "litellm_credential_name={name} matched none of the {} loaded credentials; the request runs without it",
                registry.credential_list().len()
            );
            return Ok(());
        };
        let values = &item.credential_values;
        if self.api_key.is_none()
            && let Some(key) = values.0.get("api_key")
            && !matches!(key, CredentialValue::Null)
        {
            let JsonData::String(text) = key.expose_json() else {
                return Err(Failure::RequiredString("api_key"));
            };
            self.api_key = Some(SecretString::from(text));
        }
        fill(&mut self.api_base, values, "api_base")?;
        fill(&mut self.custom_llm_provider, values, "custom_llm_provider")?;
        fill(&mut self.ssl_verify, values, "ssl_verify")?;
        fill(&mut self.extra_headers, values, "extra_headers")?;
        fill(&mut self.extra_body, values, "extra_body")?;
        fill(&mut self.timeout, values, "timeout")?;
        fill(&mut self.request_timeout, values, "request_timeout")?;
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
