use betterlite_db::budget_permission_rows::JsonData;

use super::Row;
use super::json::router_settings;

// the decoded copy of the key payload LiteLLM builds before writing and never returns
#[derive(Debug)]
pub struct SavedToken {
    pub aliases: JsonData,
    pub config: JsonData,
    pub metadata: JsonData,
    pub permissions: JsonData,
    pub model_max_budget: JsonData,
    pub router_settings: JsonData,
    pub expires: JsonData,
}

#[derive(Debug, thiserror::Error)]
pub enum SavedTokenError {
    #[error("the saved {field} copy does not decode")]
    Json {
        field: &'static str,
        #[source]
        source: serde_json::Error,
    },
}

// a decode failure here aborts the generation before the user or key write starts
pub fn validate_saved_token(row: &Row) -> Result<(), SavedTokenError> {
    saved_token(row).map(drop)
}

pub fn saved_token(row: &Row) -> Result<SavedToken, SavedTokenError> {
    Ok(SavedToken {
        aliases: decoded(row, "aliases")?,
        config: decoded(row, "config")?,
        metadata: decoded(row, "metadata")?,
        permissions: decoded(row, "permissions")?,
        model_max_budget: decoded(row, "model_max_budget")?,
        router_settings: row
            .get("router_settings")
            .map_or(JsonData::Null, router_settings),
        expires: row.get("expires").cloned().unwrap_or(JsonData::Null),
    })
}

fn decoded(row: &Row, field: &'static str) -> Result<JsonData, SavedTokenError> {
    let Some(value) = row.get(field) else {
        return Ok(JsonData::Null);
    };
    let JsonData::String(text) = value else {
        return Ok(value.clone());
    };
    serde_json::from_str(text).map_err(|source| SavedTokenError::Json { field, source })
}
