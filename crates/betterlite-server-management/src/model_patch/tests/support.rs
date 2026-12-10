#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_repository::config::{ConfigError, decode_config_json};
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_repository::decoder::TeamRecord;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::{LiteLLMTeamTable, TeamBase, TeamFields};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredValue};
use betterlite_server_base::router_dependencies::error::StrategyRouterWriteError;
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use secrecy::ExposeSecret as _;
use secrecy::SecretString;

use crate::jobs::ptu::attribution::PtuAttribution;
use crate::model_allowlist_rename::ModelAllowlistError;
use crate::model_block::reload::WriteReload;
use crate::model_effective_fields::error::ModelFieldError;
use crate::model_ptu_pricing::catalog::LoadedCatalog;
use crate::model_reload::cache::ReconcileOutcome;
use crate::model_team_assignment::catalog::LiveCostMap;
use crate::model_team_assignment::error::ModelTeamAssignmentError;
use crate::model_team_assignment::types::{PreparedUpdate, StoredDeployment, UpdateDeployment};
use crate::model_write_fields::member::{MemberRouterWrite, MemberWrite};
use crate::model_write_fields::teams::TeamRows;
use crate::team_fields::rows::TeamObjectCache;
use crate::team_models::store::{TeamModelStore, TeamModelStoreError};

use super::super::ports::{
    GeneralSettingsReader, MemberGrant, MemberMarker, PatchAudit, PatchAuditEntry, PatchPolicy,
    RenameRequest, RenameSync, RenameSyncError,
};
use super::super::store::{PatchStore, StoredRow};

const KEY: &str = "model-patch-tests-key";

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

// the text stored in litellm_params for a string the test wrote through the test cipher
pub(crate) fn sealed(value: &str) -> String {
    let stored = StoredValue::<Infallible>::Text(SecretString::from(value.to_owned()));
    match cipher()
        .encrypt_value(stored, None)
        .expect("the test cipher seals")
    {
        StoredValue::Text(text) => text.expose_secret().to_owned(),
        StoredValue::Other(never) => match never {},
    }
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

pub(crate) fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).expect("the fixture is a JSON object")
}

pub(crate) fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

pub(crate) fn row_of(
    model_id: &str,
    model_name: &str,
    params: JsonObject,
    info: JsonObject,
    blocked: bool,
) -> StoredRow {
    let mut dump = JsonObject::new();
    dump.insert("model_id".to_owned(), text(model_id));
    dump.insert("model_name".to_owned(), text(model_name));
    dump.insert("litellm_params".to_owned(), Json::Object(params.clone()));
    dump.insert("model_info".to_owned(), Json::Object(info.clone()));
    dump.insert("blocked".to_owned(), Json::Bool(blocked));
    dump.insert("created_at".to_owned(), text("2026-01-01T00:00:00"));
    dump.insert("created_by".to_owned(), text("creator"));
    dump.insert("updated_at".to_owned(), text("2026-01-01T00:00:00"));
    dump.insert("updated_by".to_owned(), text("creator"));
    let deployment = StoredDeployment {
        model_id: model_id.to_owned(),
        model_name: model_name.to_owned(),
        litellm_params: params,
        model_info: info,
        blocked,
    };
    StoredRow { deployment, dump }
}

// The table patch_model reads and writes: one row, and the update it was asked to make.
pub(crate) struct FakePatchStore {
    pub(crate) connected: bool,
    pub(crate) row: Mutex<Option<StoredRow>>,
    pub(crate) writes: Mutex<Vec<Recorded>>,
    pub(crate) read_failure: bool,
    pub(crate) missing_after_write: bool,
}

#[derive(Clone)]
pub(crate) struct Recorded {
    pub(crate) model_id: String,
    pub(crate) update: PreparedUpdate,
    pub(crate) updated_by: String,
    pub(crate) updated_at: String,
}

impl FakePatchStore {
    pub(crate) fn with_row(row: StoredRow) -> Self {
        Self {
            connected: true,
            row: Mutex::new(Some(row)),
            writes: Mutex::new(Vec::new()),
            read_failure: false,
            missing_after_write: false,
        }
    }

    pub(crate) fn without_row() -> Self {
        Self {
            connected: true,
            row: Mutex::new(None),
            writes: Mutex::new(Vec::new()),
            read_failure: false,
            missing_after_write: false,
        }
    }

    pub(crate) fn writes(&self) -> Vec<Recorded> {
        self.writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl PatchStore for FakePatchStore {
    fn connected(&self) -> bool {
        self.connected
    }

    async fn read(&self, _model_id: &str) -> Result<Option<StoredRow>, ModelTeamAssignmentError> {
        if self.read_failure {
            return Err(ModelTeamAssignmentError::Failure {
                message: String::from("the read failed"),
            });
        }
        Ok(self
            .row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }

    async fn update(
        &self,
        model_id: &str,
        update: &PreparedUpdate,
        updated_by: &str,
        updated_at: &str,
    ) -> Result<StoredRow, ModelTeamAssignmentError> {
        self.writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Recorded {
                model_id: model_id.to_owned(),
                update: update.clone(),
                updated_by: updated_by.to_owned(),
                updated_at: updated_at.to_owned(),
            });
        if self.missing_after_write {
            return Err(ModelTeamAssignmentError::Failure {
                message: super::super::error::MISSING_ROW.to_owned(),
            });
        }
        let parse = |source: serde_json::Error| ModelTeamAssignmentError::Row { source };
        let params: JsonObject = serde_json::from_str(&update.litellm_params).map_err(parse)?;
        let info: JsonObject = serde_json::from_str(&update.model_info).map_err(parse)?;
        let blocked = update.blocked.unwrap_or(false);
        Ok(row_of(model_id, &update.model_name, params, info, blocked))
    }
}

// The policy port B1213 fills in the route; a member grant always marks the row.
pub(crate) enum CredentialRefusal {
    NotFound(String),
}

pub(crate) struct FakePolicy {
    pub(crate) credential: Option<CredentialRefusal>,
    pub(crate) strategy: bool,
    pub(crate) marker: MemberMarker,
}

impl Default for FakePolicy {
    fn default() -> Self {
        Self {
            credential: None,
            strategy: false,
            marker: MemberMarker::Unchanged,
        }
    }
}

#[async_trait]
impl PatchPolicy for FakePolicy {
    async fn check_credential_name(
        &self,
        _incoming: Option<&JsonObject>,
        _existing: Option<&JsonObject>,
    ) -> Result<(), ModelFieldError> {
        match &self.credential {
            Some(CredentialRefusal::NotFound(name)) => Err(ModelFieldError::CredentialNotFound {
                credential_name: name.clone(),
            }),
            None => Ok(()),
        }
    }

    fn check_strategy(
        &self,
        _incoming: Option<&JsonObject>,
        _existing: Option<&JsonObject>,
    ) -> Result<(), ModelFieldError> {
        if self.strategy {
            return Err(ModelFieldError::RouterModel(
                StrategyRouterWriteError::UnexpectedSettings {
                    model: String::from("gpt-4o"),
                    settings: String::from("complexity_router_config"),
                },
            ));
        }
        Ok(())
    }

    fn member_marker(
        &self,
        _incoming: Option<&JsonObject>,
        _existing: &StoredDeployment,
        grant: MemberGrant,
    ) -> MemberMarker {
        if grant == MemberGrant::MemberAutoRouter {
            return MemberMarker::Set;
        }
        self.marker
    }
}

#[derive(Default)]
pub(crate) struct FakeRename {
    pub(crate) calls: Mutex<Vec<(String, String, String)>>,
    pub(crate) fail: bool,
}

impl FakeRename {
    pub(crate) fn calls(&self) -> Vec<(String, String, String)> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl RenameSync for FakeRename {
    async fn renamed(&self, request: &RenameRequest<'_>) -> Result<(), RenameSyncError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((
                request.model_id.to_owned(),
                request.old_name.to_owned(),
                request.new_name.to_owned(),
            ));
        if self.fail {
            return Err(RenameSyncError::Allowlists(
                ModelAllowlistError::UnknownKind {
                    kind: String::from("broken"),
                },
            ));
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct FakeAudit {
    pub(crate) entries: Mutex<Vec<PatchAuditEntry>>,
}

impl FakeAudit {
    pub(crate) fn entries(&self) -> Vec<PatchAuditEntry> {
        std::mem::take(&mut *self.entries.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl PatchAudit for FakeAudit {
    fn schedule(&self, entry: PatchAuditEntry) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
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

    pub(crate) fn failing() -> Self {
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
pub(crate) struct NoLive;

#[async_trait]
impl LiveCostMap for NoLive {
    async fn cost_entry(
        &self,
        _cipher: &DbCipher,
        _stored_params: &JsonObject,
        _incoming_model_info: &JsonObject,
    ) -> JsonObject {
        JsonObject::new()
    }
}

#[derive(Default)]
pub(crate) struct NoCatalog;

impl LoadedCatalog for NoCatalog {
    fn entry(&self, _key: &str) -> Option<JsonObject> {
        None
    }
}

// The general_settings row the storage flag resolver reads, or the failure the debug log hides.
pub(crate) enum SettingsAnswer {
    Row(&'static str),
    Missing,
    Failing,
}

pub(crate) struct SettingsReader(pub(crate) SettingsAnswer);

#[async_trait]
impl GeneralSettingsReader for SettingsReader {
    async fn general_settings(&self) -> Result<Option<JsonData>, ConfigError> {
        match self.0 {
            SettingsAnswer::Row(text) => {
                let row = serde_json::from_str(text).expect("the settings row is JSON");
                Ok(Some(row))
            }
            SettingsAnswer::Missing => Ok(None),
            SettingsAnswer::Failing => {
                let source = decode_config_json(b"{").expect_err("the broken row is not JSON");
                Err(ConfigError::Json(source))
            }
        }
    }
}

pub(crate) struct GrantingRouter;

#[async_trait]
impl MemberRouterWrite for GrantingRouter {
    type Patch = UpdateDeployment;
    type Stored = StoredDeployment;
    type Grant = ();
    type Refusal = Infallible;

    async fn authorize(
        &self,
        _caller: &TeamCaller,
        _team: &LiteLLMTeamTable,
        _write: MemberWrite<'_, Self::Patch, Self::Stored>,
    ) -> Result<Self::Grant, Self::Refusal> {
        Ok(())
    }
}

pub(crate) struct RefusingRouter;

#[async_trait]
impl MemberRouterWrite for RefusingRouter {
    type Patch = UpdateDeployment;
    type Stored = StoredDeployment;
    type Grant = ();
    type Refusal = String;

    async fn authorize(
        &self,
        _caller: &TeamCaller,
        _team: &LiteLLMTeamTable,
        _write: MemberWrite<'_, Self::Patch, Self::Stored>,
    ) -> Result<Self::Grant, Self::Refusal> {
        Err(String::from("the member policy refused"))
    }
}

pub(crate) struct FakeTeamRows {
    teams: BTreeMap<String, LiteLLMTeamTable>,
}

impl FakeTeamRows {
    pub(crate) fn with_team(team_id: &str) -> Self {
        Self::with_teams(&[team_id])
    }

    pub(crate) fn with_teams(team_ids: &[&str]) -> Self {
        let mut teams = BTreeMap::new();
        for team_id in team_ids {
            teams.insert(
                (*team_id).to_owned(),
                LiteLLMTeamTable {
                    fields: TeamFields {
                        base: TeamBase {
                            team_id: (*team_id).to_owned(),
                            ..serde_json::from_str("{}").expect("the empty team base decodes")
                        },
                        ..serde_json::from_str("{}").expect("the empty team fields decode")
                    },
                },
            );
        }
        Self { teams }
    }
}

#[async_trait]
impl TeamRows for FakeTeamRows {
    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, TeamQueryError> {
        Ok(self.teams.get(team_id).cloned())
    }
}

// No team row: a team-model patch reaches the grant and fails like a team deleted from the database.
pub(crate) struct FakeTeamStore;

#[async_trait]
impl TeamModelStore for FakeTeamStore {
    async fn find_team(&self, _team_id: &str) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        Ok(None)
    }

    async fn append_models(
        &self,
        _team_id: &str,
        _models: &[String],
    ) -> Result<(), TeamModelStoreError> {
        Ok(())
    }

    async fn write(
        &self,
        _team_id: &str,
        _models: Option<&[String]>,
        _now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        Ok(None)
    }
}

#[derive(Default)]
pub(crate) struct FakeCache;

#[async_trait]
impl TeamObjectCache for FakeCache {
    async fn store_team(
        &self,
        _team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), InvalidationError> {
        Ok(())
    }
}
