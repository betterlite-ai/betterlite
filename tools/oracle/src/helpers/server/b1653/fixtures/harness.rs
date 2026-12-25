use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::auth_identity::roles::Role as AccountRole;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::coordination_redis_routes::audit::CoordinationRedisAudit;
use betterlite_server_ops::coordination_redis_routes::database::GeneralSettingsRows;
use betterlite_server_ops::coordination_redis_routes::invalidation::GeneralSettingsInvalidation;
use betterlite_server_ops::coordination_redis_routes::probe::DisposableRedisFactory;
use betterlite_server_ops::coordination_redis_routes::settings::{
    CoordinationSettings, SettingsFailure,
};
use betterlite_server_ops::coordination_redis_routes::state::CoordinationRedisRoutesState;
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use super::super::{Call, Role};
use super::connections::{CaseProbe, ProbeCounters};
use super::records::RecordingAudit;
use super::settings::CaseSettings;

pub(crate) struct World {
    settings: Arc<CaseSettings>,
    pub(crate) database: Option<Arc<CaseDatabase>>,
    pub(crate) invalidation: Arc<CountInvalidation>,
    pub(crate) probe: Arc<CaseProbe>,
    pub(crate) audit: Arc<RecordingAudit>,
    config: Arc<ProxyConfigState>,
    secrets: LiveSecrets,
}

impl World {
    pub(crate) fn build(call: &Call) -> Self {
        let db = call.db.unwrap_or(true);
        let persisted = if db { call.persisted_row.clone() } else { None };
        let current = Self::coordination_block(call, persisted.as_ref());
        let mut config = ProxyConfigState::new(
            PathBuf::from("/config.yaml"),
            call.store_model_in_db.unwrap_or(true),
        );
        config
            .general_settings
            .load_yaml(call.file_general_settings.clone());
        let secrets = LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::new(AsyncMutex::new(call.environment.clone())),
        };
        Self {
            settings: Arc::new(CaseSettings {
                current,
                secrets: secrets.clone(),
            }),
            database: db.then(|| Arc::new(CaseDatabase::new(persisted))),
            invalidation: Arc::new(CountInvalidation {
                calls: AtomicUsize::new(0),
            }),
            probe: Arc::new(CaseProbe {
                plan: call.probe,
                message: call.probe_message.clone().unwrap_or_default(),
                counters: Arc::new(ProbeCounters::default()),
            }),
            audit: Arc::new(RecordingAudit {
                enabled: call.audit.unwrap_or(true),
                records: Mutex::new(Vec::new()),
            }),
            config: Arc::new(config),
            secrets,
        }
    }

    fn coordination_block(call: &Call, persisted: Option<&Value>) -> Option<Value> {
        persisted
            .and_then(|row| row.get("coordination_redis"))
            .filter(|block| block.is_object())
            .or_else(|| {
                call.file_general_settings
                    .get("coordination_redis")
                    .filter(|block| block.is_object())
            })
            .cloned()
    }

    pub(crate) fn state(&self) -> CoordinationRedisRoutesState {
        let settings: Arc<dyn CoordinationSettings> = Arc::<CaseSettings>::clone(&self.settings);
        let database = self
            .database
            .as_ref()
            .map(|database| -> Arc<dyn GeneralSettingsRows> {
                Arc::<CaseDatabase>::clone(database)
            });
        let invalidation: Arc<dyn GeneralSettingsInvalidation> =
            Arc::<CountInvalidation>::clone(&self.invalidation);
        let probe: Arc<dyn DisposableRedisFactory> = Arc::<CaseProbe>::clone(&self.probe);
        let audit: Arc<dyn CoordinationRedisAudit> = Arc::<RecordingAudit>::clone(&self.audit);
        CoordinationRedisRoutesState {
            settings,
            database,
            invalidation,
            probe,
            audit,
            config: Arc::clone(&self.config),
            cache_is_redis: false,
            secrets: self.secrets.clone(),
        }
    }
}

// The caller: a proxy admin or its view-only role, with user_api_key_dict's key fields.
pub(crate) fn context(role: Role) -> Result<AuthContext, Box<HelperError>> {
    let (account, key_role) = match role {
        Role::ProxyAdmin => (AccountRole::PlatformAdmin, "proxy_admin"),
        Role::ProxyAdminViewer => (AccountRole::PlatformViewer, "proxy_admin_viewer"),
    };
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    fields.insert("user_id".to_owned(), JsonData::String("oracle".to_owned()));
    fields.insert(
        "user_role".to_owned(),
        JsonData::String(key_role.to_owned()),
    );
    fields.insert(
        "api_key".to_owned(),
        JsonData::String("sk-hashed-value".to_owned()),
    );
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()?;
    let value = json!({
        "principal_type": "human",
        "subject": "caller",
        "auth_method": "api_key",
        "roles": [account],
    });
    let mut principal: Principal = serde_json::from_value(value).or_value_error()?;
    principal.source_key = SourceKey(Some(key));
    Ok(AuthContext { principal })
}

pub(crate) struct CaseDatabase {
    row: Mutex<Option<Value>>,
    writes: Mutex<Vec<Value>>,
}

impl CaseDatabase {
    pub(crate) const fn new(row: Option<Value>) -> Self {
        Self {
            row: Mutex::new(row),
            writes: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn last_write(&self) -> Value {
        self.writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last()
            .cloned()
            .unwrap_or(Value::Null)
    }
}

#[async_trait]
impl GeneralSettingsRows for CaseDatabase {
    async fn read(&self) -> Result<Option<JsonValue>, SettingsFailure> {
        Ok(self
            .row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }

    async fn write(&self, row: &JsonValue) -> Result<(), SettingsFailure> {
        self.writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(row.clone());
        *self.row.lock().unwrap_or_else(PoisonError::into_inner) = Some(row.clone());
        Ok(())
    }
}

pub(crate) struct CountInvalidation {
    pub(crate) calls: AtomicUsize,
}

#[async_trait]
impl GeneralSettingsInvalidation for CountInvalidation {
    async fn invalidate(&self) -> Result<(), SettingsFailure> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}
