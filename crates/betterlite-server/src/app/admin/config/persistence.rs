use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_config::sections::settings::{
    DbRow, JsonValue, Section, SettingsStore, changed_section_keys::changed_section_keys,
    settings_store::Resolution,
};
use betterlite_server_mcp::proxy_config_state::{
    database::merge_section_values, error::ConfigStateError, save::save_config,
    snapshot::ConfigWithBaseline, state::ProxyConfigState,
};
use betterlite_server_ops::{
    cache_settings_update::route::StoreModelInDbSettings, callback_config::ports::ConfigSaver,
};

use crate::shared_ports::settings::ProxySettingsStore;

impl StoreModelInDbSettings for ProxySettingsStore {
    fn store_model_in_db(&self) -> bool {
        // The guard is synchronous. A busy config cannot authorize an edit.
        self.state
            .config
            .try_lock()
            .is_ok_and(|config| config.store_model_in_db_enabled())
    }
}

#[async_trait]
impl ConfigSaver for ProxySettingsStore {
    async fn save_config(&self, config: ConfigWithBaseline) -> Result<(), ConfigStateError> {
        persist(self, config, true).await
    }
}

pub(super) async fn persist(
    store: &ProxySettingsStore,
    mut config: ConfigWithBaseline,
    require_storage: bool,
) -> Result<(), ConfigStateError> {
    let database = store.state.database.as_ref().map(|db| db.store.as_ref());
    let mut staged = {
        let live = store.state.config.lock().await;
        ProxyConfigState {
            general_settings: live.general_settings.clone(),
            router_settings: live.router_settings.clone(),
            litellm_settings: live.litellm_settings.clone(),
            environment_variables: SettingsStore::from(Section::EnvironmentVariables),
            config_file_path: live.config_file_path.clone(),
            store_model_in_db: live.store_model_in_db,
            snapshot: live.snapshot(),
        }
    };
    // A reload between the guard and persistence must never redirect a database edit to the file.
    let enabled = staged.store_model_in_db_enabled();
    if !enabled && require_storage {
        return Err(ConfigStateError::InvalidSetting {
            field: "store_model_in_db",
            expected: "enabled",
        });
    }
    let original = (
        staged.general_settings.clone(),
        staged.litellm_settings.clone(),
        staged.router_settings.clone(),
    );
    let baseline = config.baseline.clone().unwrap_or_else(|| staged.snapshot());
    save_config(&mut staged, &mut config, false, database).await?;
    if database.is_none() || !enabled {
        return Ok(());
    }
    let mut guard = store.state.config.lock().await;
    let current = &mut *guard;
    for (section, before, after, live) in [
        (
            Section::GeneralSettings,
            original.0,
            staged.general_settings,
            &mut current.general_settings,
        ),
        (
            Section::LitellmSettings,
            original.1,
            staged.litellm_settings,
            &mut current.litellm_settings,
        ),
        (
            Section::RouterSettings,
            original.2,
            staged.router_settings,
            &mut current.router_settings,
        ),
    ] {
        if *live == before {
            *live = after;
        } else if before != after {
            let changes = changed_section_keys(&row(section, &before), &row(section, &after));
            if let Some(merged) =
                merge_section_values(&row(section, live), &changes.changed, &changes.removed)
            {
                live.apply_db_row(DbRow::from(section), merged);
            }
        }
    }
    reconcile(&mut current.snapshot, &baseline, staged.snapshot);
    drop(guard);
    Ok(())
}

fn row(section: Section, store: &SettingsStore) -> BTreeMap<String, JsonValue> {
    store
        .iter()
        .filter(|(key, _)| section.row_for(key) == DbRow::from(section))
        .filter_map(|(key, _)| match store.resolution(key) {
            Resolution::Db(value) => Some((key.to_owned(), value.clone())),
            Resolution::Config(_) | Resolution::Unset => None,
        })
        .collect()
}

fn reconcile(
    current: &mut BTreeMap<String, JsonValue>,
    baseline: &BTreeMap<String, JsonValue>,
    saved: BTreeMap<String, JsonValue>,
) {
    for (name, value) in saved {
        let original = baseline.get(&name);
        if original == Some(&value) {
            continue;
        }
        if let (Some(JsonValue::Object(live)), JsonValue::Object(next)) =
            (current.get_mut(&name), &value)
        {
            let before = original.and_then(JsonValue::as_object);
            live.retain(|key, _| {
                next.contains_key(key) || before.is_none_or(|old| !old.contains_key(key))
            });
            for (key, field) in next {
                if before.and_then(|old| old.get(key)) != Some(field) {
                    live.insert(key.clone(), field.clone());
                }
            }
        } else {
            current.insert(name, value);
        }
    }
}
