#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType, Role};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::finops::cloudzero_settings::{CloudZeroSettings, CloudZeroSettingsWrite};
use betterlite_server_base::auth_context::AuthContext;
use secrecy::SecretString;
use serde::de::DeserializeOwned;
use tower::ServiceExt as _;

use crate::finops::cloudzero::schedule::dry_run::{DryRunExport, DryRunSummary};
use crate::finops::cloudzero_routes::backend::{
    CloudZeroBackend, CloudZeroRunError, CloudZeroStoreError, ExportRequest,
};
use crate::finops::cloudzero_routes::routes;
use crate::finops::cloudzero_routes::state::CloudZeroRoutesState;

#[derive(Default)]
struct FakeState {
    settings: Option<CloudZeroSettings>,
    decrypt_failure: bool,
    written: Option<CloudZeroSettingsWrite>,
    deleted: bool,
    dry_run_result: Option<DryRunExport>,
    dry_run_error: Option<CloudZeroRunError>,
    dry_run_limits: Vec<Option<i64>>,
    export_error: Option<CloudZeroRunError>,
    export_calls: Vec<(Option<CloudZeroSettings>, ExportRequest)>,
}

#[derive(Clone, Default)]
pub(crate) struct FakeCloudZero {
    state: Arc<Mutex<FakeState>>,
}

impl FakeCloudZero {
    pub(crate) fn with_settings(settings: CloudZeroSettings) -> Self {
        let fake = Self::default();
        fake.lock().settings = Some(settings);
        fake
    }

    pub(crate) fn with_decrypt_failure() -> Self {
        let fake = Self::default();
        fake.lock().decrypt_failure = true;
        fake
    }

    pub(crate) fn with_dry_run(self, result: DryRunExport) -> Self {
        self.lock().dry_run_result = Some(result);
        self
    }

    pub(crate) fn with_dry_run_error(self, error: CloudZeroRunError) -> Self {
        self.lock().dry_run_error = Some(error);
        self
    }

    pub(crate) fn with_export_error(self, error: CloudZeroRunError) -> Self {
        self.lock().export_error = Some(error);
        self
    }

    pub(crate) fn state(&self) -> CloudZeroRoutesState {
        CloudZeroRoutesState {
            backend: Some(Arc::new(self.clone())),
        }
    }

    pub(crate) fn written(&self) -> Option<CloudZeroSettingsWrite> {
        self.lock().written.clone()
    }

    pub(crate) fn deleted(&self) -> bool {
        self.lock().deleted
    }

    pub(crate) fn limits(&self) -> Vec<Option<i64>> {
        self.lock().dry_run_limits.clone()
    }

    pub(crate) fn export_calls(&self) -> Vec<(Option<CloudZeroSettings>, ExportRequest)> {
        self.lock().export_calls.clone()
    }

    fn lock(&self) -> MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl CloudZeroBackend for FakeCloudZero {
    async fn read_settings(&self) -> Result<Option<CloudZeroSettings>, CloudZeroStoreError> {
        let state = self.lock();
        if state.decrypt_failure {
            return Err(CloudZeroStoreError::DecryptFailed);
        }
        Ok(state.settings.clone())
    }

    async fn write_settings(
        &self,
        settings: CloudZeroSettingsWrite,
    ) -> Result<(), CloudZeroStoreError> {
        self.lock().written = Some(settings);
        Ok(())
    }

    async fn delete_settings(&self) -> Result<bool, CloudZeroStoreError> {
        let mut state = self.lock();
        let found = state.settings.is_some();
        state.deleted = found;
        state.settings = None;
        drop(state);
        Ok(found)
    }

    async fn dry_run(&self, limit: Option<i64>) -> Result<DryRunExport, CloudZeroRunError> {
        let mut state = self.lock();
        state.dry_run_limits.push(limit);
        if let Some(error) = state.dry_run_error.clone() {
            return Err(error);
        }
        Ok(state.dry_run_result.clone().unwrap_or_else(empty_export))
    }

    async fn export(
        &self,
        settings: Option<CloudZeroSettings>,
        request: ExportRequest,
    ) -> Result<(), CloudZeroRunError> {
        let mut state = self.lock();
        state.export_calls.push((settings, request));
        if let Some(error) = state.export_error.clone() {
            return Err(error);
        }
        drop(state);
        Ok(())
    }
}

pub(crate) fn empty_export() -> DryRunExport {
    DryRunExport {
        usage_data: Vec::new(),
        cbf_data: Vec::new(),
        summary: DryRunSummary::default(),
    }
}

pub(crate) fn stored_settings() -> CloudZeroSettings {
    CloudZeroSettings {
        api_key: Some(SecretString::from("sk-1234567890abcd")),
        connection_id: Some(String::from("connection-1")),
        timezone: Some(String::from("UTC")),
    }
}

pub(crate) fn caller(roles: &[Role]) -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: String::from("caller"),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: roles.to_vec(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey::default(),
        },
    }
}

pub(crate) fn admin() -> AuthContext {
    caller(&[Role::PlatformAdmin])
}

pub(crate) fn viewer() -> AuthContext {
    caller(&[Role::PlatformViewer])
}

pub(crate) fn internal_user() -> AuthContext {
    caller(&[])
}

pub(crate) fn request(
    method: &str,
    uri: &str,
    who: Option<AuthContext>,
    body: Option<&str>,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(context) = who {
        builder = builder.extension(context);
    }
    match body {
        Some(text) => builder
            .header("content-type", "application/json")
            .body(Body::from(text.to_owned()))
            .expect("a request"),
        None => builder.body(Body::empty()).expect("a request"),
    }
}

pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    body: Vec<u8>,
}

impl Reply {
    pub(crate) fn json<T>(&self) -> T
    where
        T: DeserializeOwned,
    {
        serde_json::from_slice(&self.body).expect("a JSON body")
    }

    pub(crate) fn detail(&self) -> String {
        self.json::<DetailBody>().detail.error
    }

    pub(crate) fn issues(&self) -> Vec<TestIssue> {
        self.json::<IssueBody>().detail
    }
}

#[derive(serde::Deserialize)]
struct DetailBody {
    detail: DetailMessage,
}

#[derive(serde::Deserialize)]
struct DetailMessage {
    error: String,
}

#[derive(serde::Deserialize)]
struct IssueBody {
    detail: Vec<TestIssue>,
}

#[derive(serde::Deserialize)]
pub(crate) struct TestIssue {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) loc: Vec<String>,
    pub(crate) msg: String,
}

pub(crate) fn get_request(uri: &str, who: Option<AuthContext>) -> Request<Body> {
    request("GET", uri, who, None)
}

pub(crate) fn put_request(uri: &str, who: Option<AuthContext>, body: &str) -> Request<Body> {
    request("PUT", uri, who, Some(body))
}

pub(crate) fn post_request(uri: &str, who: Option<AuthContext>, body: &str) -> Request<Body> {
    request("POST", uri, who, Some(body))
}

pub(crate) fn delete_request(uri: &str, who: Option<AuthContext>) -> Request<Body> {
    request("DELETE", uri, who, None)
}

pub(crate) async fn call(state: &CloudZeroRoutesState, request: Request<Body>) -> Reply {
    let response = routes(state.clone())
        .oneshot(request)
        .await
        .expect("the route answers");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("a response body");
    Reply {
        status,
        body: body.to_vec(),
    }
}

pub(crate) fn row(fields: &[(&str, JsonData)]) -> BTreeMap<String, JsonData> {
    fields
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

pub(crate) fn number(value: i64) -> JsonData {
    JsonData::Number(serde_json::Number::from(value))
}

pub(crate) fn decimal(text: &str) -> JsonData {
    JsonData::Number(text.parse().expect("a JSON number"))
}
