use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_config::sections::audit_events::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_secrets::callback_vars::{Transform, transform_callback_vars};
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredCipher};
use betterlite_server_base::audit_events::callbacks::TrackerSpawner;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::ConfiguredAuditSettings;
use betterlite_server_base::audit_events::sink::{AuditRepositoryError, SystemAuditClock};
use betterlite_server_base::team_access::access::OrgRoles;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::team_callback_policy::audit::{
    TeamAuditWriter, TeamCallbackAudit,
};
use betterlite_server_management::team_callback_policy::error::{ErrorDetail, HttpFailure};
use betterlite_server_management::team_fields::rows::TeamObjectCache;
use betterlite_server_management::team_logging_controls::store::{
    TeamLoggingStore, TeamLoggingStoreError,
};
use secrecy::SecretString;
use serde_json::json;
use tokio_util::task::TaskTracker;

use super::input::{Failure, MemberCase, TeamCase};

pub(super) fn case_cipher() -> DbCipher {
    StoredCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from("b1211-salt")),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

// the team row the case stores, with callback_vars encrypted at rest when the case says so
pub(super) fn case_team(
    case: &TeamCase,
    stored_encrypted: bool,
    cipher: &DbCipher,
) -> Result<LiteLLMTeamTable, Box<HelperError>> {
    let plain = serde_json::to_value(&case.metadata)?;
    let metadata = if stored_encrypted {
        transform_callback_vars(&plain, &Transform::Encrypt(cipher))
    } else {
        plain
    };
    let members: Vec<_> = case.members_with_roles.iter().map(member).collect();
    let raw = json!({
        "team_id": case.team_id,
        "organization_id": case.organization_id,
        "metadata": metadata,
        "members_with_roles": members,
    });
    let data: JsonData = serde_json::from_value(raw)?;
    LiteLLMTeamTable::try_from(data).or_value_error()
}

fn member(case: &MemberCase) -> serde_json::Value {
    json!({
        "user_id": case.user_id,
        "user_email": case.user_email,
        "role": case.role,
    })
}

pub(super) struct CaseStore {
    team: Option<LiteLLMTeamTable>,
    find_failure: Option<Failure>,
    update_failure: Option<Failure>,
    update_missing: bool,
    written: Mutex<Vec<String>>,
}

impl CaseStore {
    pub(super) const fn new(
        team: Option<LiteLLMTeamTable>,
        find_failure: Option<Failure>,
        update_failure: Option<Failure>,
        update_missing: bool,
    ) -> Self {
        Self {
            team,
            find_failure,
            update_failure,
            update_missing,
            written: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn first_written(&self) -> Option<String> {
        self.written
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .first()
            .cloned()
    }

    pub(super) fn wrote(&self) -> bool {
        !self
            .written
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }
}

#[async_trait]
impl TeamLoggingStore for CaseStore {
    async fn find_team(
        &self,
        _team_id: &str,
    ) -> Result<Option<LiteLLMTeamTable>, TeamLoggingStoreError> {
        failure(self.find_failure)?;
        Ok(self.team.clone())
    }

    // the row is recorded before the injected failure, as the Python fake records it before raising
    async fn update_metadata(
        &self,
        _team_id: &str,
        metadata: &str,
    ) -> Result<Option<LiteLLMTeamTable>, TeamLoggingStoreError> {
        self.written
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(metadata.to_owned());
        failure(self.update_failure)?;
        if self.update_missing {
            return Ok(None);
        }
        let Some(team) = self.team.as_ref() else {
            return Ok(None);
        };
        let parsed: JsonData =
            serde_json::from_str(metadata).map_err(|error| storage_failure(&error))?;
        let JsonData::Object(fields) = parsed else {
            return Err(TeamLoggingStoreError::Failed {
                message: String::from("the written metadata is not an object"),
            });
        };
        let mut updated = team.clone();
        updated.fields.base.metadata = Some(fields);
        Ok(Some(updated))
    }
}

fn storage_failure(error: &serde_json::Error) -> TeamLoggingStoreError {
    TeamLoggingStoreError::Failed {
        message: error.to_string(),
    }
}

// the exception the store raises, mapping the Python fake's HTTPException, ProxyException and RuntimeError
fn failure(case: Option<Failure>) -> Result<(), TeamLoggingStoreError> {
    match case {
        None => Ok(()),
        Some(Failure::Http) => Err(TeamLoggingStoreError::RaisedHttp(HttpFailure {
            status: StatusCode::IM_A_TEAPOT,
            detail: ErrorDetail::Error {
                error: String::from("teapot"),
            },
        })),
        Some(Failure::Proxy) => Err(TeamLoggingStoreError::Raised(Box::new(proxy_exception()))),
        Some(Failure::Runtime) => Err(TeamLoggingStoreError::Failed {
            message: String::from("boom"),
        }),
    }
}

fn proxy_exception() -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: String::from("proxy says no"),
        error_type: String::from("proxy_error"),
        param: Some(String::from("p")),
        code: ExceptionCode::Status(409),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

pub(super) struct CaseOrgRoles(pub(super) bool);

#[async_trait]
impl OrgRoles for CaseOrgRoles {
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(self.0)
    }
}

#[derive(Default)]
pub(super) struct CaseCache {
    teams: Mutex<Vec<String>>,
}

impl CaseCache {
    pub(super) fn refreshed(&self) -> bool {
        !self
            .teams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }
}

#[async_trait]
impl TeamObjectCache for CaseCache {
    async fn store_team(
        &self,
        team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), InvalidationError> {
        self.teams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(team_id.to_owned());
        Ok(())
    }
}

// audit logging is off on both sides, so the comparison stays on LiteLLM's MIT fallback path
pub(super) fn case_audit() -> TeamCallbackAudit {
    TeamCallbackAudit {
        settings: Arc::new(ConfiguredAuditSettings {
            config: Settings {
                store_audit_logs: Some(false),
                store_audit_logs_env: None,
                audit_log_callbacks: Vec::new(),
                s3_audit_callback_params: None,
            },
            callbacks: Vec::new(),
        }),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| String::from("b1211-audit-row")),
        writer: Arc::new(UnusedWriter),
        spawner: Arc::new(TrackerSpawner {
            tasks: TaskTracker::new(),
        }),
        litellm_proxy_admin_name: None,
    }
}

struct UnusedWriter;

#[async_trait]
impl TeamAuditWriter for UnusedWriter {
    async fn write(&self, _record: AuditLogRecord) -> Result<(), AuditRepositoryError> {
        Ok(())
    }
}
