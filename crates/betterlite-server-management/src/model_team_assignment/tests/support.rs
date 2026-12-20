#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::model_secrets::PreparedModel;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_repository::decoder::TeamRecord;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::{LiteLLMTeamTable, TeamBase, TeamFields};
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_model_info::metadata::ModelMetadataSource;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{
    Algorithm, CipherSettings, DecryptPolicy, FailureLog, FailureValue, OsNonces, StoredValue,
};
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::error::ModelTeamAssignmentError;
use super::super::types::{
    AutoRouterCatalog, ConfigChangePublisher, ModelTable, PatchSources, PreparedUpdate,
    StoredDeployment, TeamDeletion,
};
use crate::jobs::ptu::attribution::PtuAttribution;
use crate::model_ptu_pricing::catalog::LoadedCatalog;
use crate::model_reload::cache::{PublishedModel, ReconcileOutcome, ReloadFailure, ServingRouter};
use crate::model_write_fields::teams::TeamRows;
use crate::team_fields::rows::TeamObjectCache;
use crate::team_model_cleanup::deployments::{DeploymentRow, DeploymentRows};
use crate::team_model_cleanup::error::CleanupError;
use crate::team_models::store::{TeamModelStore, TeamModelStoreError};

pub(crate) const KEY: &str = "model-team-assignment-tests-key";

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
    let mut cipher = cipher();
    cipher.settings.signing_key = None;
    cipher
}

pub(crate) fn sealed(text: &str) -> String {
    let stored = StoredValue::<Infallible>::Text(SecretString::from(text.to_owned()));
    match cipher()
        .encrypt_value(stored, None)
        .expect("the value seals")
    {
        StoredValue::Text(ciphertext) => ciphertext.expose_secret().to_owned(),
        StoredValue::Other(never) => match never {},
    }
}

pub(crate) fn opened(sealed: &str) -> Option<String> {
    let policy = DecryptPolicy {
        log: FailureLog::Debug,
        value: FailureValue::Nothing,
    };
    let stored = StoredValue::<()>::Text(SecretString::from(sealed.to_owned()));
    match cipher().decrypt_value(stored, "test", policy) {
        Some(StoredValue::Text(plain)) => Some(plain.expose_secret().to_owned()),
        Some(StoredValue::Other(())) | None => None,
    }
}

pub(crate) fn object(entries: Vec<(&str, Json)>) -> JsonObject {
    entries
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
}

pub(crate) fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

pub(crate) fn number(value: i64) -> Json {
    Json::Number(serde_json::Number::from(value))
}

pub(crate) fn amount(value: serde_json::Number) -> Json {
    Json::Number(value)
}

pub(crate) fn stored(
    model_id: &str,
    model_name: &str,
    litellm_params: JsonObject,
    model_info: JsonObject,
) -> StoredDeployment {
    StoredDeployment {
        model_id: model_id.to_owned(),
        model_name: model_name.to_owned(),
        litellm_params,
        model_info,
        blocked: false,
    }
}

pub(crate) struct Flag {
    pub(crate) enabled: bool,
}

// the cipher, catalog doubles and PTU flag an update_db_model call reads, with no entries by default
pub(crate) struct MergeSources {
    pub(crate) cipher: DbCipher,
    pub(crate) live: FakeLiveCostMap,
    pub(crate) loaded: FakeLoadedCatalog,
    pub(crate) flag: Flag,
}

impl MergeSources {
    pub(crate) fn new() -> Self {
        Self {
            cipher: cipher(),
            live: FakeLiveCostMap {
                entries: BTreeMap::new(),
            },
            loaded: FakeLoadedCatalog {
                entries: BTreeMap::new(),
            },
            flag: Flag { enabled: true },
        }
    }

    pub(crate) fn failing() -> Self {
        Self {
            cipher: failing_cipher(),
            ..Self::new()
        }
    }

    pub(crate) fn sources(&self) -> PatchSources<'_> {
        PatchSources {
            cipher: &self.cipher,
            live: &self.live,
            loaded: &self.loaded,
            attribution: &self.flag,
        }
    }
}

#[async_trait]
impl PtuAttribution for Flag {
    async fn enabled(&self) -> bool {
        self.enabled
    }
}

pub(crate) struct FakeLiveCostMap {
    pub(crate) entries: BTreeMap<String, JsonObject>,
}

impl ModelMetadataSource for FakeLiveCostMap {
    type Error = Infallible;

    fn get_model_info(
        &self,
        model: &str,
        _keys: &mut ModelCostKeys,
    ) -> impl Future<Output = Result<Option<JsonObject>, Infallible>> + Send {
        ready(Ok(self.entries.get(model).cloned()))
    }
}

pub(crate) struct FakeLoadedCatalog {
    pub(crate) entries: BTreeMap<String, JsonObject>,
}

impl LoadedCatalog for FakeLoadedCatalog {
    fn entry(&self, key: &str) -> Option<JsonObject> {
        self.entries.get(key).cloned()
    }
}

#[derive(Default)]
pub(crate) struct FakeModelTable {
    pub(crate) created: Mutex<Vec<PreparedModel>>,
    pub(crate) updates: Mutex<Vec<(String, PreparedUpdate)>>,
    pub(crate) fail: bool,
}

impl FakeModelTable {
    pub(crate) fn failing() -> Self {
        Self {
            created: Mutex::new(Vec::new()),
            updates: Mutex::new(Vec::new()),
            fail: true,
        }
    }

    pub(crate) fn created(&self) -> Vec<PreparedModel> {
        self.created
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn updates(&self) -> Vec<(String, PreparedUpdate)> {
        self.updates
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
            false,
        )
    }

    async fn update(
        &self,
        model_id: &str,
        update: &PreparedUpdate,
    ) -> Result<StoredDeployment, ModelTeamAssignmentError> {
        self.updates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((model_id.to_owned(), update.clone()));
        if self.fail {
            return Err(ModelTeamAssignmentError::Failure {
                message: String::from("the update failed"),
            });
        }
        parsed(
            model_id,
            &update.model_name,
            &update.litellm_params,
            &update.model_info,
            update.blocked.unwrap_or(false),
        )
    }
}

fn parsed(
    model_id: &str,
    model_name: &str,
    litellm_params: &str,
    model_info: &str,
    blocked: bool,
) -> Result<StoredDeployment, ModelTeamAssignmentError> {
    let parse = |source: serde_json::Error| ModelTeamAssignmentError::Row { source };
    Ok(StoredDeployment {
        model_id: model_id.to_owned(),
        model_name: model_name.to_owned(),
        litellm_params: serde_json::from_str(litellm_params).map_err(parse)?,
        model_info: serde_json::from_str(model_info).map_err(parse)?,
        blocked,
    })
}

// TeamModelStore over one team row: absent, or present with an optional models list.
pub(crate) struct FakeStore {
    pub(crate) team_id: String,
    pub(crate) present: bool,
    pub(crate) models: Mutex<Option<Vec<String>>>,
    pub(crate) appended: Mutex<Vec<Vec<String>>>,
    pub(crate) writes: Mutex<Vec<Option<Vec<String>>>>,
    pub(crate) write_calls: Mutex<usize>,
    pub(crate) fail_write: bool,
    pub(crate) fail_write_call: Option<usize>,
}

impl FakeStore {
    pub(crate) fn present(team_id: &str, models: Option<Vec<String>>) -> Self {
        Self {
            team_id: team_id.to_owned(),
            present: true,
            models: Mutex::new(models),
            appended: Mutex::new(Vec::new()),
            writes: Mutex::new(Vec::new()),
            write_calls: Mutex::new(0),
            fail_write: false,
            fail_write_call: None,
        }
    }

    pub(crate) fn absent(team_id: &str) -> Self {
        Self {
            present: false,
            ..Self::present(team_id, None)
        }
    }

    pub(crate) fn failing_write(team_id: &str, models: Option<Vec<String>>) -> Self {
        Self {
            fail_write: true,
            ..Self::present(team_id, models)
        }
    }

    // the append's write succeeds and the later grant delete's write fails
    pub(crate) fn failing_second_write(team_id: &str, models: Option<Vec<String>>) -> Self {
        Self {
            fail_write_call: Some(2),
            ..Self::present(team_id, models)
        }
    }

    pub(crate) fn models(&self) -> Option<Vec<String>> {
        self.models
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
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
        let mut calls = self
            .write_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *calls = calls.saturating_add(1);
        if self.fail_write || self.fail_write_call == Some(*calls) {
            return Err(TeamModelStoreError::Database(DbError::NoDbConnected));
        }
        drop(calls);
        self.writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(models.map(<[String]>::to_vec));
        if let Some(granted) = models {
            *self.models.lock().unwrap_or_else(PoisonError::into_inner) = Some(granted.to_vec());
        }
        Ok(Some(self.record()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CachedTeam {
    pub(crate) team_id: String,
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
        team_id: &str,
        team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), InvalidationError> {
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(CachedTeam {
            team_id: team_id.to_owned(),
            models: team.team.fields.base.models.clone(),
        });
        Ok(())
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

// TeamRows over a fixed set of rows, the auth read allow_team_model_action makes.
#[derive(Default)]
pub(crate) struct FakeTeamRows {
    pub(crate) teams: BTreeMap<String, LiteLLMTeamTable>,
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
        let mut teams = BTreeMap::new();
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

pub(crate) struct FakeDeployments {
    pub(crate) rows: Vec<DeploymentRow>,
    pub(crate) prefixes: Mutex<Vec<String>>,
}

impl FakeDeployments {
    pub(crate) fn of(rows: Vec<DeploymentRow>) -> Self {
        Self {
            rows,
            prefixes: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl DeploymentRows for FakeDeployments {
    async fn deployments_with_prefix(
        &self,
        prefix: &str,
    ) -> Result<Vec<DeploymentRow>, CleanupError> {
        self.prefixes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(prefix.to_owned());
        Ok(self
            .rows
            .iter()
            .filter(|row| row.model_name.starts_with(prefix))
            .cloned()
            .collect())
    }
}

pub(crate) fn deployment_row(model_name: &str, model_info: JsonObject) -> DeploymentRow {
    DeploymentRow {
        model_name: model_name.to_owned(),
        model_info: Json::Object(model_info),
    }
}

#[derive(Default)]
pub(crate) struct FakeDeletion {
    pub(crate) ids: Vec<String>,
    pub(crate) fail: bool,
    pub(crate) team_ids: Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl TeamDeletion for FakeDeletion {
    async fn delete_team_rows(
        &self,
        team_ids: &[String],
    ) -> Result<Vec<String>, ModelTeamAssignmentError> {
        self.team_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(team_ids.to_vec());
        if self.fail {
            return Err(ModelTeamAssignmentError::Failure {
                message: String::from("the delete rolled back"),
            });
        }
        Ok(self.ids.clone())
    }
}

#[derive(Default)]
pub(crate) struct FakePublisher {
    pub(crate) published: Mutex<Vec<String>>,
    pub(crate) fail: bool,
}

impl FakePublisher {
    pub(crate) fn failing() -> Self {
        Self {
            published: Mutex::new(Vec::new()),
            fail: true,
        }
    }

    pub(crate) fn published(&self) -> Vec<String> {
        self.published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl ConfigChangePublisher for FakePublisher {
    async fn publish(&self, object_type: &str) -> Result<(), ModelTeamAssignmentError> {
        self.published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(object_type.to_owned());
        if self.fail {
            return Err(ModelTeamAssignmentError::Failure {
                message: String::from("the publish failed"),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeCatalog {
    pub(crate) removed: Arc<Mutex<Vec<BTreeSet<String>>>>,
}

impl FakeCatalog {
    // a handle the test reads while the delete future still borrows the catalog
    pub(crate) fn shared(&self) -> Arc<Mutex<Vec<BTreeSet<String>>>> {
        Arc::clone(&self.removed)
    }
}

impl AutoRouterCatalog for FakeCatalog {
    fn remove_catalog_entries(&mut self, model_ids: &BTreeSet<String>) {
        self.removed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(model_ids.clone());
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeRouter {
    pub(crate) deleted: Arc<Mutex<Vec<String>>>,
}

impl FakeRouter {
    // a handle the test reads while the delete future still borrows the router
    pub(crate) fn shared(&self) -> Arc<Mutex<Vec<String>>> {
        Arc::clone(&self.deleted)
    }
}

#[async_trait]
impl ServingRouter for FakeRouter {
    fn published_models(&self) -> Vec<PublishedModel> {
        Vec::new()
    }

    fn delete_deployment(&mut self, model_id: &str) {
        self.deleted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(model_id.to_owned());
    }

    fn drop_strategy_routers(&mut self, _model_names: &BTreeSet<String>) {}

    async fn reload(
        &mut self,
        _repository: &ModelRepository<'_>,
    ) -> Result<ReconcileOutcome, ReloadFailure> {
        Ok(ReconcileOutcome::default())
    }
}
