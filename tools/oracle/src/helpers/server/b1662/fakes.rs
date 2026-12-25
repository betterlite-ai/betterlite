use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::settings::JsonValue;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::ui_theme_routes::ports::{
    ConfigOverlayPort, ConfigOverlayPortError, ReloadedConfig, ThemeAudit, ThemeAuditEntry,
    ThemeStorage, ThemeStorageError,
};

// B8379's reload: the same config for every call
pub(crate) struct Overlay {
    pub(crate) values: BTreeMap<String, JsonValue>,
}

#[async_trait]
impl ConfigOverlayPort for Overlay {
    async fn reload_config(&self) -> Result<ReloadedConfig, ConfigOverlayPortError> {
        Ok(ReloadedConfig {
            values: self.values.clone(),
            baseline: None,
        })
    }
}

// B8380's two saves, recording what PATCH persisted
#[derive(Default)]
pub(crate) struct Storage {
    pub(crate) enabled: bool,
    pub(crate) saved: Mutex<Vec<BTreeMap<String, JsonValue>>>,
    pub(crate) environment_saves: Mutex<Vec<BTreeMap<String, Option<String>>>>,
}

#[async_trait]
impl ThemeStorage for Storage {
    fn store_model_in_db(&self) -> bool {
        self.enabled
    }

    async fn save_config(&self, config: ReloadedConfig) -> Result<(), ThemeStorageError> {
        self.saved
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(config.values);
        Ok(())
    }

    async fn save_environment_variables(
        &self,
        changes: BTreeMap<String, Option<String>>,
    ) -> Result<(), ThemeStorageError> {
        self.environment_saves
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(changes);
        Ok(())
    }
}

// B065's queue, recording the audit PATCH enqueues
#[derive(Default)]
pub(crate) struct Audit {
    pub(crate) entries: Mutex<Vec<ThemeAuditEntry>>,
}

#[async_trait]
impl ThemeAudit for Audit {
    async fn record_theme_update(&self, entry: ThemeAuditEntry) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }
}

// the caller B052 hands the route: a platform role maps to the proxy role the handlers read
pub(crate) fn auth_context(role: &str) -> Result<AuthContext, Box<HelperError>> {
    let roles = match role {
        "proxy_admin" => r#"["platform_admin"]"#,
        "proxy_admin_viewer" => r#"["platform_viewer"]"#,
        _ => "[]",
    };
    let source = format!(
        r#"{{"principal_type":"human","subject":"oracle","user":{{"id":"oracle"}},"roles":{roles},"auth_method":"api_key"}}"#
    );
    let principal: Principal = serde_json::from_str(&source)?;
    Ok(AuthContext { principal })
}
