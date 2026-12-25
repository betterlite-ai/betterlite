use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_config::sections::audit_events::Settings as AuditPolicy;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredCipher};
use betterlite_server_base::audit_events::callbacks::{AuditCallbackFuture, AuditTaskSpawner};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::ConfiguredAuditSettings;
use betterlite_server_base::audit_events::sink::{AuditRepositoryError, SystemAuditClock};
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::team_callback_policy::audit::{
    TeamAuditWriter, TeamCallbackAudit,
};
use betterlite_server_management::team_callbacks::store::{StoreError, TeamCallbackStore};
use betterlite_server_management::team_fields::rows::TeamObjectCache;
use rust_decimal::Decimal;
use secrecy::SecretString;

use super::input::Call;

const SALT_KEY: &str = "b057-oracle-salt";

pub(super) struct World {
    pub(super) store: FakeStore,
    pub(super) cache: FakeCache,
    pub(super) cipher: DbCipher,
    pub(super) access: TeamAccess,
    pub(super) audit: TeamCallbackAudit,
}

pub(super) fn build(call: &Call) -> Result<World, String> {
    let team = call
        .team
        .as_ref()
        .map(|value| LiteLLMTeamTable::try_from(value.clone()))
        .transpose()
        .map_err(|error| error.to_string())?;
    let organization = team
        .as_ref()
        .and_then(|row| row.fields.base.organization_id.clone());
    let admins = if call.caller.org_admin {
        organization.map_or_else(Vec::new, |org| vec![(call.caller.user_id.clone(), org)])
    } else {
        Vec::new()
    };
    Ok(World {
        store: FakeStore {
            team: Mutex::new(team),
        },
        cache: FakeCache {
            fail: call.refresh_fails,
        },
        cipher: cipher(),
        access: TeamAccess {
            org_roles: Arc::new(FakeOrgRoles { admins }),
        },
        audit: audit_disabled(),
    })
}

// the stored metadata after the call, or null when the store holds no row
pub(super) fn metadata(world: &World) -> serde_json::Value {
    let guard = world
        .store
        .team
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let stored = guard.as_ref().map(|row| row.fields.base.metadata.clone());
    drop(guard);
    let Some(metadata) = stored else {
        return serde_json::Value::Null;
    };
    serde_json::to_value(metadata).unwrap_or(serde_json::Value::Null)
}

fn cipher() -> DbCipher {
    StoredCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from(SALT_KEY)),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

pub(super) struct FakeStore {
    team: Mutex<Option<LiteLLMTeamTable>>,
}

#[async_trait]
impl TeamCallbackStore for FakeStore {
    async fn find_team(&self, _team_id: &str) -> Result<Option<LiteLLMTeamTable>, StoreError> {
        Ok(self
            .team
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }

    async fn write_metadata(
        &self,
        _team_id: &str,
        metadata_json: &str,
    ) -> Result<Option<LiteLLMTeamTable>, StoreError> {
        let metadata: BTreeMap<String, JsonData> =
            serde_json::from_str(metadata_json).map_err(StoreError::Encode)?;
        let mut guard = self.team.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(row) = guard.as_mut() else {
            return Ok(None);
        };
        row.fields.base.metadata = Some(metadata);
        let written = row.clone();
        drop(guard);
        Ok(Some(written))
    }
}

pub(super) struct FakeCache {
    fail: bool,
}

#[async_trait]
impl TeamObjectCache for FakeCache {
    async fn store_team(
        &self,
        _team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), InvalidationError> {
        if self.fail {
            return Err(InvalidationError::SpendOutOfRange(Decimal::ZERO));
        }
        Ok(())
    }
}

struct FakeOrgRoles {
    admins: Vec<(String, String)>,
}

#[async_trait]
impl OrgRoles for FakeOrgRoles {
    async fn is_org_admin(
        &self,
        user_id: &str,
        organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(self
            .admins
            .iter()
            .any(|(admin, organization)| admin == user_id && organization == organization_id))
    }
}

struct NoopSpawner;

impl AuditTaskSpawner for NoopSpawner {
    fn spawn(&self, _task: AuditCallbackFuture) {}
}

struct NullWriter;

#[async_trait]
impl TeamAuditWriter for NullWriter {
    async fn write(&self, _record: AuditLogRecord) -> Result<(), AuditRepositoryError> {
        Ok(())
    }
}

fn audit_disabled() -> TeamCallbackAudit {
    TeamCallbackAudit {
        settings: Arc::new(ConfiguredAuditSettings {
            config: AuditPolicy {
                store_audit_logs: Some(false),
                store_audit_logs_env: None,
                audit_log_callbacks: Vec::new(),
                s3_audit_callback_params: None,
            },
            callbacks: Vec::new(),
        }),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| "audit-1".to_owned()),
        writer: Arc::new(NullWriter),
        spawner: Arc::new(NoopSpawner),
        litellm_proxy_admin_name: None,
    }
}
