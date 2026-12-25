use std::collections::BTreeMap;

use tokio_postgres::Client;

use crate::dashboard::payload::JsonPayload;
use crate::error::FixtureError;

// updated_at has no column default, since Prisma writes it, so the seed sets it beside created_at's default
const INSERT: &str = "INSERT INTO \"LiteLLM_ConfigOverrides\" (\"config_type\",\"config_value\",\"updated_at\") VALUES ($1,$2::text::jsonb,CURRENT_TIMESTAMP)";

// a null value is stored as JSON null, which LiteLLM's vault and CyberArk readers treat as no stored override
pub(crate) async fn seed(
    client: &Client,
    rows: &BTreeMap<String, JsonPayload>,
) -> Result<(), FixtureError> {
    for (config_type, value) in rows {
        let text = serde_json::to_string(value)
            .map_err(|source| FixtureError::ConfigOverrideNotSerializable { source })?;
        client
            .execute(INSERT, &[config_type, &text])
            .await
            .map_err(FixtureError::Database)?;
    }
    Ok(())
}
