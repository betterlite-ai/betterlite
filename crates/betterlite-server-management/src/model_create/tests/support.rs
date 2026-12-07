#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::model_secrets::PreparedModel;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_repository::decoder::TeamRecord;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::{LiteLLMTeamTable, TeamBase, TeamFields};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{
    Algorithm, CipherSettings, DecryptPolicy, FailureLog, FailureValue, OsNonces, StoredValue,
};
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use crate::jobs::ptu::attribution::PtuAttribution;
use crate::model_block::reload::WriteReload;
use crate::model_effective_fields::error::Refusal;
use crate::model_reload::cache::ReconcileOutcome;
use crate::model_team_assignment::error::ModelTeamAssignmentError;
use crate::model_team_assignment::types::{
    MIRRORED_PRICING_FIELDS, ModelTable, PreparedUpdate, StoredDeployment,
};
use crate::model_write_fields::teams::TeamRows;
use crate::team_fields::rows::TeamObjectCache;
use crate::team_models::store::{TeamModelStore, TeamModelStoreError};

use crate::model_create::checks::ModelWriteChecks;
use crate::model_create::error::CheckRefusal;
use crate::model_create::slack::{AddedAlert, ModelAddedAlerts, SlackAlertError};

const KEY: &str = "model-create-tests-key";

pub(crate) fn cipher() -> DbCipher {
    DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from(KEY.to_owned())),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

// no signing key: every encrypt_value call fails with MissingKey
pub(crate) fn failing_cipher() -> DbCipher {
    let mut configured = cipher();
    configured.settings.signing_key = None;
    configured
}

// opens a stored litellm_params text with the test key, for the tests that inspect what was sealed
pub(crate) fn opened(sealed: &str) -> Option<String> {
    let policy = DecryptPolicy {
        log: FailureLog::Debug,
        value: FailureValue::Original,
    };
    let stored = StoredValue::<()>::Text(SecretString::from(sealed.to_owned()));
    match cipher().decrypt_value(stored, "model_create", policy) {
        Some(StoredValue::Text(text)) => Some(text.expose_secret().to_owned()),
        Some(StoredValue::Other(())) | None => None,
    }
}

pub(crate) fn caller(user_id: &str, role: Option<UserRole>) -> TeamCaller {
    TeamCaller {
        user_id: Some(user_id.to_owned()),
        user_role: role,
        team_id: None,
        team_service_account: false,
    }
}

pub(crate) fn proxy_admin() -> TeamCaller {
    caller("admin-user", Some(UserRole::ProxyAdmin))
}

pub(crate) fn plain_user() -> TeamCaller {
    caller("plain-user", None)
}

struct NoOrgRoles;

#[async_trait]
impl OrgRoles for NoOrgRoles {
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(false)
    }
}

pub(crate) fn access() -> TeamAccess {
    TeamAccess {
        org_roles: Arc::new(NoOrgRoles),
    }
}

#[derive(Default)]
pub(crate) struct FakeTeamRows {
    pub(crate) teams: std::collections::BTreeMap<String, LiteLLMTeamTable>,
}

impl FakeTeamRows {
    pub(crate) fn with_team(team_id: &str) -> Self {
        let table = LiteLLMTeamTable {
            fields: TeamFields {
                base: TeamBase {
                    team_id: team_id.to_owned(),
                    ..serde_json::from_str("{}").expect("the empty team base decodes")
                },
                ..serde_json::from_str("{}").expect("the empty team fields decode")
            },
        };
        let mut teams = std::collections::BTreeMap::new();
        teams.insert(team_id.to_owned(), table);
        Self { teams }
    }
}

#[async_trait]
impl TeamRows for FakeTeamRows {
    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, TeamQueryError> {
        Ok(self.teams.get(team_id).cloned())
    }
}

#[derive(Default)]
pub(crate) struct FakeModelTable {
    pub(crate) created: Mutex<Vec<PreparedModel>>,
    pub(crate) fail: bool,
}

impl FakeModelTable {
    pub(crate) fn failing() -> Self {
        Self {
            created: Mutex::new(Vec::new()),
            fail: true,
        }
    }

    pub(crate) fn created(&self) -> Vec<PreparedModel> {
        self.created
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl ModelTable for FakeModelTable {
    async fn create(
        &self,
        model: &PreparedModel,
    ) -> Result<StoredDeployment, ModelTeamAssignmentError> {
        self.created
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(model.clone());
        if self.fail {
            return Err(ModelTeamAssignmentError::Failure {
                message: String::from("the insert failed"),
            });
        }
        parsed(
            &model.model_id,
            &model.model_name,
            &model.litellm_params,
            &model.model_info,
        )
    }

    async fn update(
        &self,
        _model_id: &str,
        _update: &PreparedUpdate,
    ) -> Result<StoredDeployment, ModelTeamAssignmentError> {
        Err(ModelTeamAssignmentError::Failure {
            message: String::from("the create path never updates"),
        })
    }
}

fn parsed(
    model_id: &str,
    model_name: &str,
    litellm_params: &str,
    model_info: &str,
) -> Result<StoredDeployment, ModelTeamAssignmentError> {
    let parse = |source: serde_json::Error| ModelTeamAssignmentError::Row { source };
    let mut deployment = StoredDeployment {
        model_id: model_id.to_owned(),
        model_name: model_name.to_owned(),
        litellm_params: serde_json::from_str(litellm_params).map_err(parse)?,
        model_info: serde_json::from_str(model_info).map_err(parse)?,
        blocked: false,
    };
    // PostgresModelTable mirrors these onto model_info on every read, and the fake answers like the table
    for field in MIRRORED_PRICING_FIELDS {
        if let Some(rate) = deployment
            .litellm_params
            .get(field)
            .filter(|rate| !matches!(rate, Json::Null))
        {
            deployment.model_info.insert(field.to_owned(), rate.clone());
        }
    }
    Ok(deployment)
}

// TeamModelStore over one team row: absent, or present with an optional models list.
pub(crate) struct FakeStore {
    pub(crate) team_id: String,
    pub(crate) present: bool,
    pub(crate) models: Mutex<Option<Vec<String>>>,
    pub(crate) appended: Mutex<Vec<Vec<String>>>,
}

impl FakeStore {
    pub(crate) fn present(team_id: &str, models: Option<Vec<String>>) -> Self {
        Self {
            team_id: team_id.to_owned(),
            present: true,
            models: Mutex::new(models),
            appended: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn absent(team_id: &str) -> Self {
        Self {
            present: false,
            ..Self::present(team_id, None)
        }
    }

    pub(crate) fn appended(&self) -> Vec<Vec<String>> {
        self.appended
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self) -> TeamRecord {
        let models = self
            .models
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .unwrap_or_default();
        let mut fields = IndexMap::new();
        fields.insert(
            String::from("team_id"),
            JsonData::String(self.team_id.clone()),
        );
        fields.insert(
            String::from("models"),
            JsonData::Array(models.into_iter().map(JsonData::String).collect()),
        );
        TeamRecord { fields }
    }
}

#[async_trait]
impl TeamModelStore for FakeStore {
    async fn find_team(&self, team_id: &str) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        if !self.present || team_id != self.team_id {
            return Ok(None);
        }
        Ok(Some(self.record()))
    }

    async fn append_models(
        &self,
        team_id: &str,
        models: &[String],
    ) -> Result<(), TeamModelStoreError> {
        if team_id != self.team_id {
            return Ok(());
        }
        self.appended
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(models.to_vec());
        let mut guard = self.models.lock().unwrap_or_else(PoisonError::into_inner);
        let base = match guard.as_ref() {
            Some(existing) if !existing.is_empty() => existing.clone(),
            Some(_) | None => vec![String::from("all-proxy-models")],
        };
        let mut merged = base;
        for model in models {
            if !merged.contains(model) {
                merged.push(model.clone());
            }
        }
        *guard = Some(merged);
        drop(guard);
        Ok(())
    }

    async fn write(
        &self,
        team_id: &str,
        models: Option<&[String]>,
        _now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        if !self.present || team_id != self.team_id {
            return Ok(None);
        }
        if let Some(granted) = models {
            *self.models.lock().unwrap_or_else(PoisonError::into_inner) = Some(granted.to_vec());
        }
        Ok(Some(self.record()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CachedTeam {
    pub(crate) models: Vec<String>,
}

#[derive(Default)]
pub(crate) struct FakeCache {
    pub(crate) seen: Mutex<Option<CachedTeam>>,
}

impl FakeCache {
    pub(crate) fn seen(&self) -> Option<CachedTeam> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl TeamObjectCache for FakeCache {
    async fn store_team(
        &self,
        _team_id: &str,
        team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), InvalidationError> {
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(CachedTeam {
            models: team.team.fields.base.models.clone(),
        });
        Ok(())
    }
}

// a checks port that refuses with the given typed refusal, or passes
#[derive(Default)]
pub(crate) struct FakeChecks {
    pub(crate) refusal: Option<Refusal>,
    pub(crate) message: String,
}

impl FakeChecks {
    pub(crate) fn refusing(refusal: Refusal, message: &str) -> Self {
        Self {
            refusal: Some(refusal),
            message: message.to_owned(),
        }
    }
}

impl ModelWriteChecks for FakeChecks {
    fn check(&self, _params: &JsonObject) -> Result<(), CheckRefusal> {
        match &self.refusal {
            Some(refusal) => Err(CheckRefusal {
                message: self.message.clone(),
                refusal: refusal.clone(),
            }),
            None => Ok(()),
        }
    }
}

pub(crate) struct Flag {
    pub(crate) enabled: bool,
}

#[async_trait]
impl PtuAttribution for Flag {
    async fn enabled(&self) -> bool {
        self.enabled
    }
}

#[derive(Default)]
pub(crate) struct FakeAlerts {
    pub(crate) sent: Mutex<Vec<(String, String)>>,
    pub(crate) fail: bool,
}

impl FakeAlerts {
    pub(crate) fn failing() -> Self {
        Self {
            sent: Mutex::new(Vec::new()),
            fail: true,
        }
    }

    pub(crate) fn sent(&self) -> Vec<(String, String)> {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl ModelAddedAlerts for FakeAlerts {
    async fn model_added_alert(&self, alert: &AddedAlert<'_>) -> Result<(), SlackAlertError> {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((
                alert.model_name.to_owned(),
                alert.litellm_model_name.to_owned(),
            ));
        if self.fail {
            return Err(SlackAlertError::NotDelivered);
        }
        Ok(())
    }
}

pub(crate) struct FakeReload {
    pub(crate) outcome: ReconcileOutcome,
    pub(crate) calls: usize,
}

impl FakeReload {
    pub(crate) fn live(ids: &[&str]) -> Self {
        Self {
            outcome: ReconcileOutcome {
                still_desired: None,
                live_after: Some(ids.iter().map(|id| (*id).to_owned()).collect()),
            },
            calls: 0,
        }
    }

    pub(crate) fn idle() -> Self {
        Self {
            outcome: ReconcileOutcome::default(),
            calls: 0,
        }
    }
}

#[async_trait]
impl WriteReload for FakeReload {
    async fn reload_after_write(&mut self) -> ReconcileOutcome {
        self.calls = self.calls.saturating_add(1);
        self.outcome.clone()
    }
}

pub(crate) fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}
