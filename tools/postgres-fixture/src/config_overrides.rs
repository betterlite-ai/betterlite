use std::collections::BTreeMap;

use tokio_postgres::Client;

use crate::dashboard::payload::JsonPayload;
use crate::error::FixtureError;
use crate::seed::FixtureSeed;

// updated_at has no column default in either table, since Prisma writes it, so the seed sets it beside created_at's default
const CONFIG_OVERRIDES: &str = "INSERT INTO \"LiteLLM_ConfigOverrides\" (\"config_type\",\"config_value\",\"updated_at\") VALUES ($1,$2::text::jsonb,CURRENT_TIMESTAMP)";
const UI_SETTINGS: &str = "INSERT INTO \"LiteLLM_UISettings\" (\"id\",\"ui_settings\",\"updated_at\") VALUES ($1,$2::text::jsonb,CURRENT_TIMESTAMP)";

pub(crate) async fn seed(client: &Client, seed: &FixtureSeed) -> Result<(), FixtureError> {
    insert_rows(client, CONFIG_OVERRIDES, &seed.config_overrides).await?;
    insert_rows(client, UI_SETTINGS, &seed.ui_settings).await
}

// a null value is stored as JSON null, which LiteLLM's vault and CyberArk readers treat as no stored override
async fn insert_rows(
    client: &Client,
    statement: &str,
    rows: &BTreeMap<String, JsonPayload>,
) -> Result<(), FixtureError> {
    for (key, value) in rows {
        let text = serde_json::to_string(value)
            .map_err(|source| FixtureError::JsonRowNotSerializable { source })?;
        client
            .execute(statement, &[key, &text])
            .await
            .map_err(FixtureError::Database)?;
    }
    Ok(())
}
