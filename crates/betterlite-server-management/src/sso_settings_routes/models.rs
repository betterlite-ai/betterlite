use std::collections::BTreeMap;

use betterlite_config::sections::settings::settings_resolution::FieldSource;
use betterlite_openai::openai_base_config::Object as JsonMap;
use serde::Serialize;

use super::schema::SsoFieldSchemaRoot;

// SSOSettingsResponse: the resolved values, the resolver's own provenance, and the pydantic-style schema.
#[derive(Debug, Serialize)]
pub struct SsoSettingsResponse {
    pub values: JsonMap,
    pub provenance: BTreeMap<String, FieldSource>,
    pub field_schema: SsoFieldSchemaRoot,
}

// update_sso_settings' answer: the full submitted record, client secrets included on this authorized echo.
// No Debug: the record's client secrets are only ever written to this one authorized response body.
#[derive(Serialize)]
pub struct SsoUpdateResponse {
    pub message: &'static str,
    pub status: &'static str,
    pub settings: JsonMap,
}
