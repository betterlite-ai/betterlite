#![cfg(test)]

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::body::to_bytes;
use axum::http::Request;
use axum::http::StatusCode;
use betterlite_auth::auth_identity::records::CredentialRef;
use betterlite_auth::auth_identity::records::NetworkContext;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::records::SourceKey;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::auth_identity::roles::PrincipalType;
use betterlite_auth::auth_identity::roles::Role;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::finops::settings_row::SettingsRowError;
use betterlite_db::finops::vantage_settings::VantageSettings;
use betterlite_db::finops::vantage_settings::VantageSettingsWrite;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_server_base::auth_context::AuthContext;
use chrono::DateTime;
use chrono::Utc;
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tower::ServiceExt as _;

use super::DELETE_PATH;
use super::INIT_PATH;
use super::SETTINGS_PATH;
use super::VantageRoutesState;
use super::router;
use super::store::VantageSettingsStore;
use super::store::VantageStoreError;
use crate::finops::focus::error::ScheduleError;
use crate::finops::focus::export_schedule::ScheduleTrigger;
use crate::finops::vantage::error::VantageExportError;
use crate::finops::vantage::export::VantageExportLogger;
use crate::finops::vantage::store::VantageCallbackList;
use crate::finops::vantage::store::VantageLoggers;

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
pub(crate) struct FakeStore {
    state: Mutex<Option<VantageSettings>>,
    pub(crate) load_failure: Mutex<Option<SettingsRowError>>,
    pub(crate) save_failure: Mutex<Option<SettingsRowError>>,
    pub(crate) delete_failure: Mutex<Option<TableError>>,
    pub(crate) saves: Mutex<Vec<VantageSettingsWrite>>,
    pub(crate) deletes: Mutex<usize>,
}

impl FakeStore {
    pub(crate) fn with_settings(settings: VantageSettings) -> Arc<Self> {
        let store = Self::default();
        *lock(&store.state) = Some(settings);
        Arc::new(store)
    }

    pub(crate) fn empty() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn stored(&self) -> Option<VantageSettings> {
        lock(&self.state).clone()
    }

    pub(crate) fn saved(&self) -> Option<VantageSettingsWrite> {
        lock(&self.saves).last().cloned()
    }

    pub(crate) fn delete_count(&self) -> usize {
        *lock(&self.deletes)
    }
}

#[async_trait]
impl VantageSettingsStore for FakeStore {
    async fn load(&self) -> Result<Option<VantageSettings>, VantageStoreError> {
        let failure = lock(&self.load_failure).take();
        if let Some(error) = failure {
            return Err(VantageStoreError::Settings(error));
        }
        Ok(lock(&self.state).clone())
    }

    async fn save(&self, settings: &VantageSettingsWrite) -> Result<(), VantageStoreError> {
        let failure = lock(&self.save_failure).take();
        if let Some(error) = failure {
            return Err(VantageStoreError::Settings(error));
        }
        lock(&self.saves).push(settings.clone());
        *lock(&self.state) = Some(VantageSettings {
            api_key: Some(settings.api_key.clone()),
            integration_token: Some(settings.integration_token.clone()),
            base_url: Some(settings.base_url.clone()),
        });
        Ok(())
    }

    async fn delete(&self) -> Result<bool, VantageStoreError> {
        let failure = lock(&self.delete_failure).take();
        if let Some(error) = failure {
            return Err(VantageStoreError::Delete(error));
        }
        let mut deletes = lock(&self.deletes);
        *deletes = deletes.saturating_add(1);
        drop(deletes);
        Ok(lock(&self.state).take().is_some())
    }
}

pub(crate) struct FakeLogger;

impl VantageExportLogger for FakeLogger {
    fn registration_identity(&self) -> CallbackIdentity {
        CallbackIdentity {
            class_name: "VantageLogger".to_owned(),
            attributes: IndexMap::new(),
        }
    }

    fn scheduler_trigger(&self) -> Result<ScheduleTrigger, ScheduleError> {
        Ok(ScheduleTrigger::Interval { seconds: 30 })
    }

    fn initialize_focus_export_job(&self) -> BoxFuture<'_, Result<(), VantageExportError>> {
        Box::pin(async { Ok(()) })
    }

    fn export_usage_data(
        &self,
        _limit: Option<i64>,
        _start_time_utc: Option<DateTime<Utc>>,
        _end_time_utc: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, Result<(), VantageExportError>> {
        Box::pin(async { Ok(()) })
    }
}

pub(crate) fn loggers_with(list: VantageCallbackList) -> Arc<VantageLoggers> {
    let loggers = VantageLoggers::new();
    loggers.register(Arc::new(FakeLogger), list);
    Arc::new(loggers)
}

pub(crate) fn app(database: Option<Arc<FakeStore>>, loggers: Arc<VantageLoggers>) -> Router {
    let store = database.map(|store| -> Arc<dyn VantageSettingsStore> { store });
    router(VantageRoutesState { store, loggers })
}

pub(crate) fn settings(
    api_key: Option<&str>,
    integration_token: Option<&str>,
    base_url: Option<&str>,
) -> VantageSettings {
    VantageSettings {
        api_key: api_key.map(SecretString::from),
        integration_token: integration_token.map(SecretString::from),
        base_url: base_url.map(str::to_owned),
    }
}

pub(crate) fn decrypt_api_key_error() -> SettingsRowError {
    SettingsRowError::Decrypt {
        field: "vantage_api_key",
    }
}

pub(crate) fn decrypt_token_error() -> SettingsRowError {
    SettingsRowError::Decrypt {
        field: "vantage_integration_token",
    }
}

pub(crate) fn delete_error() -> TableError {
    TableError::MissingRow
}

pub(crate) fn caller(roles: Vec<Role>) -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: "user".to_owned(),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles,
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey::default(),
        },
    }
}

pub(crate) fn admin() -> AuthContext {
    caller(vec![Role::PlatformAdmin])
}

pub(crate) fn admin_viewer() -> AuthContext {
    caller(vec![Role::PlatformViewer])
}

pub(crate) fn plain_user() -> AuthContext {
    caller(Vec::new())
}

pub(crate) fn get_request() -> Request<Body> {
    Request::builder()
        .uri(SETTINGS_PATH)
        .body(Body::empty())
        .expect("get request")
}

pub(crate) fn update_request(body: &str) -> Request<Body> {
    json_request("PUT", SETTINGS_PATH, body)
}

pub(crate) fn init_request(body: &str) -> Request<Body> {
    json_request("POST", INIT_PATH, body)
}

pub(crate) fn delete_request() -> Request<Body> {
    Request::builder()
        .method("DELETE")
        .uri(DELETE_PATH)
        .body(Body::empty())
        .expect("delete request")
}

fn json_request(method: &str, uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .expect("json request")
}

pub(crate) fn with_caller(
    mut request: Request<Body>,
    caller: Option<&AuthContext>,
) -> Request<Body> {
    if let Some(context) = caller {
        request.extensions_mut().insert(context.clone());
    }
    request
}

pub(crate) async fn call(app: Router, request: Request<Body>) -> Reply {
    let response = app.oneshot(request).await.expect("router response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body");
    Reply {
        status,
        body: bytes.to_vec(),
    }
}

pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) body: Vec<u8>,
}

impl Reply {
    pub(crate) fn json<T>(&self) -> T
    where
        T: DeserializeOwned,
    {
        serde_json::from_slice(&self.body).expect("json body")
    }

    pub(crate) fn detail_error(&self) -> String {
        self.json::<DetailBody>().detail.error
    }

    pub(crate) fn issues(&self) -> Vec<TestIssue> {
        self.json::<IssuesBody>().detail
    }
}

#[derive(Deserialize)]
struct DetailBody {
    detail: DetailError,
}

#[derive(Deserialize)]
struct DetailError {
    error: String,
}

#[derive(Deserialize)]
struct IssuesBody {
    detail: Vec<TestIssue>,
}

#[derive(Deserialize)]
pub(crate) struct TestIssue {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) loc: Vec<TestLoc>,
    pub(crate) msg: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum TestLoc {
    Field(String),
    Index(usize),
}

pub(crate) fn loc_names(issue: &TestIssue) -> Vec<String> {
    let mut names = Vec::new();
    for part in &issue.loc {
        match part {
            TestLoc::Field(field) => names.push(field.clone()),
            TestLoc::Index(index) => names.push(index.to_string()),
        }
    }
    names
}
