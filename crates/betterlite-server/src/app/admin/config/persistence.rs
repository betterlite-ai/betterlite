use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::settings::{
    DbRow, JsonValue, SettingsStore,
    changed_section_keys::changed_section_keys,
    settings_rules::Section::{self, GeneralSettings, LitellmSettings, RouterSettings},
    settings_store::Resolution,
};
use betterlite_server_mcp::proxy_config_state::{
    database::{ConfigStateDatabase, SectionWrite, merge_section_values},
    error::ConfigStateError,
    save::save_config,
    snapshot::ConfigWithBaseline,
    state::ProxyConfigState,
};
use betterlite_server_ops::{
    cache_settings_update::route::StoreModelInDbSettings,
    callback_config::ports::ConfigSaver,
    config_fields::{ConfigFieldState, records::GENERAL_SETTINGS},
    signup_defaults_routes::state::SettingsSource as _,
};
use deadpool_postgres::Client;

use crate::state::{
    ServerState,
    auth_request_policy::{LivePolicy, RunningSettings},
};

// A stored request to enable storage can precede the running flag published by deployment sync.
impl StoreModelInDbSettings for LivePolicy {
    fn store_model_in_db(&self) -> bool {
        self.snapshot.storage.load(Ordering::Acquire)
    }
}

#[async_trait]
impl ConfigSaver for LivePolicy {
    async fn save_config(&self, config: ConfigWithBaseline) -> Result<(), ConfigStateError> {
        persist(self, config, true).await
    }
}

pub(super) async fn persist(
    policy: &LivePolicy,
    mut config: ConfigWithBaseline,
    require_storage: bool,
) -> Result<(), ConfigStateError> {
    let state = &policy.store.state;
    let mut staged = state.config.settings_snapshot().await;
    // A reload between the guard and persistence must never redirect a database edit to the file.
    if !staged.store_model_in_db && require_storage {
        return Err(ConfigStateError::InvalidSetting {
            field: "store_model_in_db",
            expected: "enabled",
        });
    }
    let (Some(db), true) = (&state.database, staged.store_model_in_db_enabled()) else {
        return save_config(&mut staged, &mut config, false, None).await;
    };
    let old = (
        staged.general_settings.clone(),
        staged.litellm_settings.clone(),
        staged.router_settings.clone(),
    );
    let baseline = config.baseline.clone().unwrap_or_else(|| staged.snapshot());
    save_config(&mut staged, &mut config, false, Some(db.store.as_ref())).await?;
    let mut live = state.config.lock().await;
    apply_saved(&mut live, old, staged, &baseline);
    policy.snapshot.publish(&live);
    Ok(())
}

fn apply_saved(
    live: &mut ProxyConfigState,
    old: (SettingsStore, SettingsStore, SettingsStore),
    staged: ProxyConfigState,
    baseline: &ConfigMap,
) {
    let ProxyConfigState {
        general_settings: general,
        litellm_settings: litellm,
        router_settings: router,
        snapshot,
        ..
    } = staged;
    for (section, before, after, current) in [
        (GeneralSettings, old.0, general, &mut live.general_settings),
        (LitellmSettings, old.1, litellm, &mut live.litellm_settings),
        (RouterSettings, old.2, router, &mut live.router_settings),
    ] {
        if *current == before {
            *current = after;
            continue;
        }
        if before != after {
            let changes = changed_section_keys(&row(section, &before), &row(section, &after));
            if let Some(merged) =
                merge_section_values(&row(section, current), &changes.changed, &changes.removed)
            {
                current.apply_db_row(DbRow::from(section), merged);
            }
        }
    }
    reconcile(&mut live.snapshot, baseline, snapshot);
}

fn row(section: Section, store: &SettingsStore) -> ConfigMap {
    store
        .iter()
        .filter(|(key, _)| section.row_for(key) == DbRow::from(section))
        .filter_map(|(key, _)| match store.resolution(key) {
            Resolution::Db(value) => Some((key.to_owned(), value.clone())),
            Resolution::Config(_) | Resolution::Unset => None,
        })
        .collect()
}

fn reconcile(current: &mut ConfigMap, baseline: &ConfigMap, saved: ConfigMap) {
    for (name, value) in saved {
        let original = baseline.get(&name);
        if original == Some(&value) {
            continue;
        }
        match (current.get_mut(&name), value) {
            (Some(JsonValue::Object(live)), JsonValue::Object(next)) => {
                let before = original.and_then(JsonValue::as_object);
                live.retain(|key, _| {
                    next.contains_key(key) || before.is_none_or(|old| !old.contains_key(key))
                });
                live.extend(
                    next.into_iter()
                        .filter(|(key, field)| before.and_then(|old| old.get(key)) != Some(field)),
                );
            }
            (_, replacement) => {
                current.insert(name, replacement);
            }
        }
    }
}

pub(super) fn fields(state: &ServerState) -> ConfigFieldState {
    let mut fields = state.shared.general_settings.state.clone();
    if let Some(db) = &mut fields.database {
        db.store = Arc::new(FieldWriter {
            inner: Arc::clone(&db.store),
            policy: Arc::clone(&state.shared.config_sync.policy),
        });
    }
    fields
}

struct FieldWriter {
    inner: Arc<dyn ConfigStateDatabase>,
    policy: Arc<RunningSettings>,
}

#[async_trait]
impl ConfigStateDatabase for FieldWriter {
    async fn field_session(&self) -> Result<Option<Client>, ConfigStateError> {
        self.inner.field_session().await
    }

    async fn invalidate_general(&self) {
        self.inner.invalidate_general().await;
    }

    fn publish_general(&self, row: &ConfigMap) {
        self.policy.field_revision.fetch_add(1, Ordering::Release);
        self.policy
            .general()
            .apply_db_row(DbRow::GeneralSettings, row.clone());
    }

    async fn insert_config(&self, rows: &[(String, JsonValue)]) -> Result<(), ConfigStateError> {
        self.inner.insert_config(rows).await?;
        self.policy.field_revision.fetch_add(1, Ordering::Release);
        // Field writes hold the live lock and apply this same row before yielding to the installer.
        for (name, value) in rows {
            if name == GENERAL_SETTINGS
                && let JsonValue::Object(entries) = value
            {
                let row = entries.clone().into_iter().collect();
                self.policy
                    .general()
                    .apply_db_row(DbRow::GeneralSettings, row);
            }
        }
        Ok(())
    }

    fn seal_environment(&self, values: &ConfigMap) -> Result<ConfigMap, ConfigStateError> {
        self.inner.seal_environment(values)
    }

    async fn merge_section(
        &self,
        write: &SectionWrite,
    ) -> Result<Option<ConfigMap>, ConfigStateError> {
        let written = self.inner.merge_section(write).await?;
        self.policy.field_revision.fetch_add(1, Ordering::Release);
        Ok(written)
    }

    async fn merge_environment_variables(
        &self,
        sealed: &ConfigMap,
        deleted: &BTreeSet<String>,
    ) -> Result<(), ConfigStateError> {
        self.inner
            .merge_environment_variables(sealed, deleted)
            .await
    }
}
