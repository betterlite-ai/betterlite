mod tests;

use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::includes::{
    IncludeError, MAX_CONFIG_BYTES, read_config, resolve_includes,
};
use betterlite_config::sections::settings::{DbRow, JsonValue, Section};
use betterlite_server_mcp::mcp::server_admin::ports::{ConfigStore, StoredConfig};
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_mcp::proxy_config_state::save::save_config;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::config_fields::ports::{
    ConfigFieldDatabase, ConfigFieldRowError, object_entries,
};
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::task::JoinSet;

const SETTINGS: &str = Section::LitellmSettings.name();
const PUBLIC: &str = "public_mcp_servers";

#[derive(Debug, Error)]
enum ReadError {
    #[error("MCP configuration reload failed: {0}")]
    Overlay(#[from] ConfigOverlayPortError),
    #[error("MCP settings read failed: {0}")]
    Row(#[from] ConfigFieldRowError),
}

impl From<ReadError> for ConfigStateError {
    fn from(error: ReadError) -> Self {
        tracing::error!(%error, "could not load MCP publication settings");
        let kind = match error {
            ReadError::Overlay(ConfigOverlayPortError::DatabaseUnavailable)
            | ReadError::Row(ConfigFieldRowError::Unavailable) => ErrorKind::NotConnected,
            ReadError::Overlay(
                ConfigOverlayPortError::Reload | ConfigOverlayPortError::PassThrough,
            )
            | ReadError::Row(ConfigFieldRowError::Read) => ErrorKind::Other,
        };
        // The config port carries read failures through its JSON reader's I/O source.
        Self::Decode {
            source: serde_json::Error::io(io::Error::new(kind, error)),
        }
    }
}

pub(super) struct ProxyConfig {
    pub(super) proxy: Arc<ProxyConfigState>,
    pub(super) live: Arc<Mutex<ProxyConfigState>>,
    pub(super) overlay: Arc<dyn ConfigOverlayPort>,
    pub(super) database: Option<ConfigFieldDatabase>,
}

impl ProxyConfig {
    // A proxy without a reloadable file still has a startup snapshot and may have stored settings.
    async fn stored_snapshot(&self) -> Result<StoredConfig, ConfigStateError> {
        let database = self
            .database
            .as_ref()
            .filter(|_| self.proxy.store_model_in_db_enabled());
        let row = match database {
            Some(backing) => {
                let value = backing
                    .rows
                    .config_param(SETTINGS)
                    .await
                    .map_err(ReadError::Row)?;
                Some(object_entries(value.as_ref()).map_err(|_invalid| {
                    ConfigStateError::InvalidStoredSection { section: SETTINGS }
                })?)
            }
            None => None,
        };
        let mut live = self.live.lock().await;
        if live.snapshot.is_empty() {
            live.snapshot = self.proxy.snapshot();
            live.litellm_settings
                .clone_from(&self.proxy.litellm_settings);
            live.config_file_path
                .clone_from(&self.proxy.config_file_path);
            live.store_model_in_db = self.proxy.store_model_in_db_enabled();
        }
        if let Some(values) = row {
            live.litellm_settings
                .apply_db_row(DbRow::LitellmSettings, values);
            let resolved = live.litellm_settings.resolved();
            live.snapshot.insert(
                SETTINGS.to_owned(),
                JsonValue::Object(resolved.into_iter().collect()),
            );
        }
        Ok(live.snapshot())
    }

    async fn stage(&self) -> ProxyConfigState {
        let live = self.live.lock().await;
        let mut state = ProxyConfigState::new(
            live.config_file_path.clone(),
            live.store_model_in_db_enabled(),
        );
        state.litellm_settings.clone_from(&live.litellm_settings);
        state.snapshot = live.snapshot();
        if state.snapshot.get(SETTINGS) == Some(&JsonValue::Null) {
            state.snapshot.remove(SETTINGS);
        }
        state
    }
}

#[async_trait]
impl ConfigStore for ProxyConfig {
    async fn get_config(&self) -> Result<StoredConfig, ConfigStateError> {
        // The overlay refreshes the shared stores and snapshot together before returning its baseline.
        let loaded = self
            .overlay
            .reload_config()
            .await
            .map_err(ReadError::Overlay)?;
        if loaded.baseline.is_some() {
            return Ok(loaded.values);
        }
        self.stored_snapshot().await
    }

    async fn save_config(&self, config: StoredConfig) -> Result<(), ConfigStateError> {
        let list = config
            .get(SETTINGS)
            .and_then(|section| section.get(PUBLIC))
            .ok_or(ConfigStateError::InvalidSetting {
                field: PUBLIC,
                expected: "present",
            })?;
        // Only the list belongs to this edit. Another settings writer can run while the handler checks IDs.
        let mut staged = self.stage().await;
        let before = staged.litellm_settings.clone();
        let database = self.database.as_ref().map(|backing| backing.store.as_ref());
        // Merge includes before editing, while environment references are still safe to persist.
        let in_database = database.is_some() && staged.store_model_in_db_enabled();
        let values = if in_database {
            staged.snapshot()
        } else {
            file_values(&staged.config_file_path).await?
        };
        let mut next = ConfigWithBaseline::from_values(values);
        set_list(&mut next.values, list.clone())?;
        if !in_database {
            check_file_size(&staged.config_file_path, &next.values)?;
        }
        save_config(&mut staged, &mut next, false, database).await?;
        let mut live = self.live.lock().await;
        set_list(&mut live.snapshot, list.clone())?;
        if live.litellm_settings == before {
            live.litellm_settings = staged.litellm_settings;
        }
        let mut settings = live.litellm_settings.resolved();
        settings.insert(PUBLIC.to_owned(), list.clone());
        live.litellm_settings.apply_runtime_values(settings);
        Ok(())
    }
}

fn check_file_size(path: &Path, values: &StoredConfig) -> Result<(), ConfigStateError> {
    let yaml = serde_saphyr::to_string(values)
        .map_err(|source| ConfigStateError::SerializeConfig { source })?;
    if u64::try_from(yaml.len()).unwrap_or(u64::MAX) > MAX_CONFIG_BYTES {
        return Err(ConfigStateError::WriteConfigFile {
            path: path.to_path_buf(),
            source: io::Error::from(ErrorKind::FileTooLarge),
        });
    }
    Ok(())
}

async fn file_values(root: &Path) -> Result<StoredConfig, ConfigStateError> {
    let location = root.to_path_buf();
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || resolve_includes(read_config(&location)?, &location));
    let source = match tasks.join_next().await {
        Some(Ok(Ok(document))) => return Ok(document),
        Some(Ok(Err(IncludeError::Read { path, source }))) => {
            return Err(ConfigStateError::WriteConfigFile { path, source });
        }
        Some(Ok(Err(error))) => io::Error::other(error),
        Some(Err(source)) => io::Error::other(source),
        None => io::Error::from(ErrorKind::Interrupted),
    };
    Err(ConfigStateError::WriteConfigFile {
        path: root.to_path_buf(),
        source,
    })
}

fn set_list(snapshot: &mut StoredConfig, list: JsonValue) -> Result<(), ConfigStateError> {
    let mut settings = object_entries(snapshot.get(SETTINGS))
        .map_err(|_invalid| ConfigStateError::InvalidStoredSection { section: SETTINGS })?;
    settings.insert(PUBLIC.to_owned(), list);
    snapshot.insert(
        SETTINGS.to_owned(),
        JsonValue::Object(settings.into_iter().collect()),
    );
    Ok(())
}
