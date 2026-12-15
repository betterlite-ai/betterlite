use betterlite_models::decisions::Json as StoredJson;
use betterlite_prompts::registry::prompt_endpoint_contracts::rows::PromptRowJson;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::to_string;

pub(super) const PROMPTS_SQL: &str = concat!(
    r#"SELECT json_build_object('id', t."id", 'prompt_id', t."prompt_id", "#,
    r#"'version', t."version", 'environment', t."environment', "#,
    r#"'created_by', t."created_by', "#,
    r#"'created_at', to_char(t."created_at", 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'), "#,
    r#"'updated_at', to_char(t."updated_at", 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'), "#,
    r#"'litellm_params', t."litellm_params", 'prompt_info', t."prompt_info""#,
    ")::text FROM"
);

#[derive(Deserialize)]
pub(super) struct StoredPromptRow {
    pub(super) id: String,
    pub(super) prompt_id: String,
    pub(super) version: i64,
    pub(super) environment: String,
    pub(super) created_by: Option<String>,
    pub(super) created_at: DateTime<Utc>,
    pub(super) updated_at: DateTime<Utc>,
    pub(super) litellm_params: StoredJson,
    pub(super) prompt_info: Option<StoredJson>,
}

pub(super) fn decode_prompt_json(value: StoredJson) -> Result<PromptRowJson, serde_json::Error> {
    match value {
        StoredJson::Text(text) => Ok(PromptRowJson::Text(text)),
        StoredJson::Object(fields) => Ok(PromptRowJson::Object(fields)),
        other @ (StoredJson::Null
        | StoredJson::Bool(_)
        | StoredJson::Number(_)
        | StoredJson::List(_)) => Ok(PromptRowJson::Text(to_string(&other)?)),
    }
}
