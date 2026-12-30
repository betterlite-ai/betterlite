use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::settings::settings_store::Resolution;
use betterlite_config::sections::settings::{DbRow, JsonValue, Section};
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::DbSession;
use betterlite_db::table_ops::ConfigParamInvalidator as _;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::{GroupAppend, PublicGroupStore};
use betterlite_server_mcp::proxy_config_state::database::postgres::{
    decode_section_values, encode_config_value,
};
use betterlite_server_mcp::proxy_config_state::database::{
    ConfigSectionTransaction as _, ConfigStateDatabase,
};
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_mcp::proxy_config_state::save::save_config;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::config_fields::rows::RedisParamChangePublisher;
use betterlite_server_ops::config_param_cache::ConfigParamCache;
use betterlite_server_ops::config_param_cache::store::ConfigParamCacheInvalidator;
use deadpool_postgres::Client;
use tokio_postgres::Error as PostgresError;

use super::{GroupWriteError, PUBLIC_AGENT_GROUPS, database_edit, refresh_groups};
use crate::state::shared::Shared;

const SECTION: Section = Section::LitellmSettings;
const ATTEMPTS: usize = 4;
const READ: &str =
    r#"SELECT xmin::text, "param_value"::text FROM "LiteLLM_Config" WHERE "param_name" = $1"#;
const CREATE: &str = r#"INSERT INTO "LiteLLM_Config" ("param_name", "param_value")
    VALUES ($1, $2::text::jsonb) ON CONFLICT ("param_name") DO NOTHING"#;
const UPDATE: &str = r#"UPDATE "LiteLLM_Config" SET "param_value" = $2::text::jsonb
    WHERE "param_name" = $1 AND xmin::text = $3"#;

#[derive(Default)]
struct Row {
    version: Option<String>,
    values: ConfigMap,
}

fn failure(source: PostgresError) -> ConfigStateError {
    ConfigStateError::Database {
        source: backend(source),
    }
}

impl Row {
    async fn read(transaction: &DbSession<'_>) -> Result<Self, ConfigStateError> {
        let Some(row) = transaction
            .query_opt(READ, &[&SECTION.name()])
            .await
            .map_err(failure)?
        else {
            return Ok(Self::default());
        };
        let version = row.try_get(0).map_err(failure)?;
        let text: Option<String> = row.try_get(1).map_err(failure)?;
        let values = text
            .as_deref()
            .map(|value| decode_section_values(SECTION, value))
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            version: Some(version),
            values,
        })
    }

    async fn write(&self, transaction: &DbSession<'_>) -> Result<bool, ConfigStateError> {
        let encoded = encode_config_value(
            &serde_json::to_value(&self.values)
                .map_err(|source| ConfigStateError::Encode { source })?,
        )?;
        let name = SECTION.name();
        let affected = match &self.version {
            Some(version) => {
                transaction
                    .execute(UPDATE, &[&name, &encoded, version])
                    .await
            }
            None => transaction.execute(CREATE, &[&name, &encoded]).await,
        }
        .map_err(failure)?;
        Ok(affected == 1)
    }
}

pub(super) async fn replace(
    staged: &mut ProxyConfigState,
    loaded: ConfigWithBaseline,
    list: &[String],
    database: &dyn ConfigStateDatabase,
) -> Result<(), GroupWriteError> {
    let mut saved = database_edit(loaded, list)?;
    // A cached baseline matching the requested list cannot prove that the current row still matches.
    if !matches!(
        staged.litellm_settings.resolution(PUBLIC_AGENT_GROUPS),
        Resolution::Config(_)
    ) && let Some(JsonValue::Object(settings)) = saved
        .baseline
        .as_mut()
        .and_then(|values| values.get_mut(SECTION.name()))
    {
        settings.remove(PUBLIC_AGENT_GROUPS);
    }
    save_config(staged, &mut saved, false, Some(database)).await?;
    Ok(())
}

pub(super) async fn append(
    client: &mut Client,
    staged: &mut ProxyConfigState,
    adding: &GroupAppend,
    running: &dyn PublicGroupStore,
) -> Result<Option<Vec<String>>, GroupWriteError> {
    for _attempt in 0..ATTEMPTS {
        let transaction = client.transaction().await.map_err(failure)?;
        let mut row = Row::read(&transaction).await?;
        let settings = &mut staged.litellm_settings;
        settings.apply_db_row(DbRow::LitellmSettings, row.values.clone());
        // Presence in the row triggers refresh even when the effective list comes from YAML.
        if row.values.contains_key(PUBLIC_AGENT_GROUPS) {
            refresh_groups(settings, running)?;
        }
        let mut list = running.groups().unwrap_or_default();
        if adding.already_public(&list) {
            return Ok(None);
        }
        list.push(adding.agent_id.clone());
        let value = JsonValue::from(list.clone());
        let key = PUBLIC_AGENT_GROUPS.to_owned();
        if matches!(settings.resolution(&key), Resolution::Config(_)) {
            staged.reject_config_owned_writes(SECTION, &ConfigMap::from([(key, value)]))?;
            return Ok(Some(list));
        }
        row.values.insert(key, value);
        // Share the section lock with MCP. xmin also detects edits made since our read.
        transaction.lock_section(SECTION).await?;
        if row.write(&transaction).await? {
            transaction.commit().await.map_err(failure)?;
            settings.apply_db_row(DbRow::LitellmSettings, row.values);
            return Ok(Some(list));
        }
        transaction.rollback().await.map_err(failure)?;
    }
    Err(GroupWriteError::Conflict)
}

pub(super) async fn invalidate(shared: &Shared) {
    let sync = &shared.config_sync;
    let cache = ConfigParamCache {
        cache: sync.config_cache.as_ref(),
        ttl_seconds: sync.config_ttl_seconds,
    };
    let publisher = RedisParamChangePublisher {
        cache: shared.redis.usage.clone(),
    };
    ConfigParamCacheInvalidator {
        cache: &cache,
        publisher: &publisher,
    }
    .invalidate_param(SECTION.name())
    .await;
}
