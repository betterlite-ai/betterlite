use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_secrets::callback_vars::{Transform, transform_callback_vars};
use betterlite_secrets::secret_codec::diagnostics::SecretDiagnostics;
use betterlite_secrets::secret_codec::{NonceSource, StoredCipher};
use serde_json::Number;

// the per-model, MCP, tag, guardrail, policy and prompt settings the helper folds into metadata
#[derive(Debug, Clone, Copy)]
pub struct MetadataLimits<'input> {
    pub model_rpm_limit: Option<&'input BTreeMap<String, JsonData>>,
    pub model_tpm_limit: Option<&'input BTreeMap<String, JsonData>>,
    pub mcp_rpm_limit: Option<&'input BTreeMap<String, i64>>,
    pub tag_rpm_limit: Option<&'input BTreeMap<String, i64>>,
    pub guardrails: Option<&'input [String]>,
    pub policies: Option<&'input [String]>,
    pub prompts: Option<&'input [String]>,
}

// JSON null only when the caller passed no metadata and no override at all
pub fn metadata_json_with_limits<N, D>(
    metadata: Option<&BTreeMap<String, JsonData>>,
    limits: MetadataLimits<'_>,
    cipher: &StoredCipher<N, D>,
) -> Result<String, serde_json::Error>
where
    N: NonceSource,
    D: SecretDiagnostics,
{
    if metadata.is_none() && !has_limits(limits) {
        return serde_json::to_string(&JsonData::Null);
    }
    let value = serde_json::to_value(JsonData::Object(merged(metadata, limits)))?;
    let encrypted = transform_callback_vars(&value, &Transform::Encrypt(cipher));
    serde_json::to_string(&encrypted)
}

const fn has_limits(limits: MetadataLimits<'_>) -> bool {
    limits.model_rpm_limit.is_some()
        || limits.model_tpm_limit.is_some()
        || limits.mcp_rpm_limit.is_some()
        || limits.tag_rpm_limit.is_some()
        || limits.guardrails.is_some()
        || limits.policies.is_some()
        || limits.prompts.is_some()
}

fn merged(
    metadata: Option<&BTreeMap<String, JsonData>>,
    limits: MetadataLimits<'_>,
) -> BTreeMap<String, JsonData> {
    let mut merged = metadata.cloned().unwrap_or_default();
    if let Some(value) = limits.model_rpm_limit {
        merged.insert(
            "model_rpm_limit".to_owned(),
            JsonData::Object(value.clone()),
        );
    }
    if let Some(value) = limits.model_tpm_limit {
        merged.insert(
            "model_tpm_limit".to_owned(),
            JsonData::Object(value.clone()),
        );
    }
    if let Some(value) = limits.mcp_rpm_limit {
        merged.insert("mcp_rpm_limit".to_owned(), integer_object(value));
    }
    if let Some(value) = limits.tag_rpm_limit {
        merged.insert("tag_rpm_limit".to_owned(), integer_object(value));
    }
    if let Some(value) = limits.guardrails {
        merged.insert(
            "guardrails".to_owned(),
            JsonData::Array(value.iter().cloned().map(JsonData::String).collect()),
        );
    }
    if let Some(value) = limits.policies {
        merged.insert(
            "policies".to_owned(),
            JsonData::Array(value.iter().cloned().map(JsonData::String).collect()),
        );
    }
    if let Some(value) = limits.prompts {
        merged.insert(
            "prompts".to_owned(),
            JsonData::Array(value.iter().cloned().map(JsonData::String).collect()),
        );
    }
    merged
}

fn integer_object(values: &BTreeMap<String, i64>) -> JsonData {
    JsonData::Object(
        values
            .iter()
            .map(|(name, value)| (name.clone(), JsonData::Number(Number::from(*value))))
            .collect(),
    )
}
