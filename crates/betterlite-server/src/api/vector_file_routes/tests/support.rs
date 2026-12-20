use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderName, Request, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_cache::payload::PayloadError;
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::auth_resource_grants::managed_rows::{
    ManagedRowsQuery, ManagedVectorStoreCache, ManagedVectorStoreRows, VectorStoreRow,
    VectorStoreRowsFailure,
};
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::TeamRequest;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::identity_grants::loaders::TeamLoader;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::ui_session_identity::UiSessionTeams;
use betterlite_context::resource_config_selection::vector_stores::{
    VectorStoreFilesConfigTag, VectorStoresConfigTag,
};
use betterlite_core::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use betterlite_core::api::file_credentials::routing::{GrantRequest, ModelGrant};
use betterlite_core::api::file_routing_ids::ManagedResourceAccessChecker;
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_core::api::vector_endpoint_access::VectorEndpointTables;
use betterlite_core::api::vector_store_access::auth::ObjectPermissionLookup;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::managed_resource_rows::files::ManagedVectorStoresTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_error::rate_limit::{ProxyRateLimitError, ProxyRateLimitErrorInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::vector_store_records::records::vector::{
    LiteLlmManagedVectorStore, VectorStoreIndexEndpoints,
};
use betterlite_openai::vector_stores::{file_endpoints, store_endpoints};
use chrono::Utc;
use indexmap::IndexMap;
use tower::ServiceExt as _;

use super::super::processing::{
    ProcessorSettings, VectorFileCall, VectorFileProcessing, VectorFileReply,
};
use super::super::routes;
use super::super::state::VectorFileRoutesState;
use crate::auth::auth_identity::AuthContext;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;

pub(crate) fn locked<Slot>(slot: &Mutex<Slot>) -> MutexGuard<'_, Slot> {
    match slot.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

pub(crate) fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn encoded(text: &str) -> String {
    URL_SAFE_NO_PAD.encode(text)
}

pub(crate) fn store(text: &str) -> LiteLlmManagedVectorStore {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        headers.insert(name.parse::<HeaderName>().unwrap(), value.parse().unwrap());
    }
    headers
}

// A caller whose key carries the fields the test names, the way the auth stage hands one to a route
pub(crate) fn context(fields: &str) -> AuthContext {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).unwrap();
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"caller","auth_method":"api_key"}"#,
    )
    .unwrap();
    principal.source_key = SourceKey(Some(key));
    AuthContext { principal }
}

// the six processor settings the route passes through unchanged
pub(crate) fn settings() -> ProcessorSettings {
    ProcessorSettings {
        user_model: Some(String::from("settings-model")),
        user_temperature: Some(0.25),
        user_request_timeout: Some(30.0),
        user_max_tokens: Some(64),
        user_api_base: Some(String::from("https://settings.test")),
        version: Some(String::from("1.105.1")),
    }
}

#[derive(Default)]
pub(crate) struct Catalog {
    credentials: IndexMap<String, JsonObject>,
}

impl Catalog {
    pub(crate) fn with(pairs: &[(&str, &str)]) -> Self {
        let mut catalog = Self::default();
        for (model_id, text) in pairs {
            catalog
                .credentials
                .insert((*model_id).to_owned(), object(text));
        }
        catalog
    }
}

impl CredentialSource for Catalog {
    type Error = ProxyException;

    fn credentials_with_provider(
        &self,
        model_id: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, ProxyException> {
        Ok(self.credentials.get(model_id).cloned())
    }
}

impl CredentialCatalog for Catalog {
    fn model_names(&self, _team_id: Option<&str>) -> Result<Vec<String>, ProxyException> {
        Ok(Vec::new())
    }

    fn model_access_groups(&self) -> Result<IndexMap<String, Vec<String>>, ProxyException> {
        Ok(IndexMap::new())
    }

    fn deployments(&self) -> Result<Vec<DeploymentRow>, ProxyException> {
        Ok(Vec::new())
    }

    fn resolved_model_info(&self, _model_id: &str) -> Result<Option<JsonObject>, ProxyException> {
        Ok(None)
    }
}

#[derive(Default)]
pub(crate) struct Grants {
    denial: Option<ProxyException>,
    asked: Mutex<Vec<String>>,
}

impl Grants {
    pub(crate) fn denying(exception: ProxyException) -> Self {
        Self {
            denial: Some(exception),
            asked: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn asked(&self) -> Vec<String> {
        locked(&self.asked).clone()
    }
}

#[async_trait]
impl ModelGrant<Catalog> for Grants {
    type Error = ProxyException;

    async fn authorize(&self, request: &GrantRequest<'_, Catalog>) -> Result<(), ProxyException> {
        locked(&self.asked).push(request.model.to_owned());
        self.denial.clone().map_or(Ok(()), Err)
    }
}

pub(crate) struct Checker {
    pub(crate) allow: bool,
}

#[async_trait]
impl ManagedResourceAccessChecker for Checker {
    async fn can_call_unified_file_id(
        &self,
        _unified_file_id: &str,
        _principal: &Principal,
    ) -> bool {
        self.allow
    }

    async fn can_call_unified_object_id(
        &self,
        _unified_object_id: &str,
        _principal: &Principal,
    ) -> bool {
        self.allow
    }
}

pub(crate) struct Tables;

impl VectorEndpointTables for Tables {
    fn store_endpoints(&self, _config: VectorStoresConfigTag) -> VectorStoreIndexEndpoints {
        store_endpoints()
    }

    fn file_endpoints(&self, _config: VectorStoreFilesConfigTag) -> VectorStoreIndexEndpoints {
        file_endpoints()
    }
}

// the grant lookups never run in these routes when the store is teamless, so nothing loads
pub(crate) struct World;

#[async_trait]
impl ObjectPermissionLookup for World {
    fn has_database(&self) -> bool {
        false
    }

    async fn load_permission(
        &self,
        _object_permission_id: &str,
    ) -> Result<Option<LiteLLMObjectPermissionTable>, PermissionError> {
        Ok(None)
    }
}

#[async_trait]
impl TeamLoader for World {
    async fn load_team(
        &self,
        request: TeamRequest<'_>,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        Err(TeamLookupError::TeamNotFound {
            team_id: request.team_id.to_owned(),
        })
    }
}

#[async_trait]
impl UiSessionTeams for World {
    fn has_database(&self) -> bool {
        false
    }

    async fn user_teams(
        &self,
        _user_id: &str,
        _fresh: bool,
    ) -> Result<Option<Vec<String>>, UserLookupError> {
        Ok(Some(Vec::new()))
    }
}

pub(crate) struct NoCache;

#[async_trait]
impl ManagedVectorStoreCache for NoCache {
    async fn read(&self, _key: &str) -> Result<Option<ManagedVectorStoresTable>, PayloadError> {
        Ok(None)
    }

    fn management_ttl(&self) -> f64 {
        0.0
    }

    async fn write(
        &self,
        _key: &str,
        _row: &ManagedVectorStoresTable,
        _ttl: f64,
    ) -> Result<(), AuthCacheError> {
        Ok(())
    }
}

pub(crate) struct NoRows;

#[async_trait]
impl ManagedVectorStoreRows for NoRows {
    async fn by_uuids(
        &self,
        _query: ManagedRowsQuery,
    ) -> Result<Vec<VectorStoreRow>, VectorStoreRowsFailure> {
        Ok(Vec::new())
    }
}

#[derive(Clone)]
pub(crate) struct RecordedCall {
    pub(crate) data: JsonObject,
    pub(crate) route_type: RouteType,
    pub(crate) model: Option<String>,
    pub(crate) settings: ProcessorSettings,
}

pub(crate) struct Processor {
    reply: Json,
    reply_headers: HeaderMap,
    failure: Option<PreCallFailure>,
    failure_headers: BTreeMap<String, String>,
    calls: Mutex<Vec<RecordedCall>>,
}

impl Processor {
    pub(crate) fn replying(text: &str) -> Self {
        Self {
            reply: json(text),
            reply_headers: HeaderMap::new(),
            failure: None,
            failure_headers: BTreeMap::new(),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn failing(failure: PreCallFailure) -> Self {
        Self {
            reply: Json::Null,
            reply_headers: HeaderMap::new(),
            failure: Some(failure),
            failure_headers: BTreeMap::new(),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn with_headers(mut self, pairs: &[(&str, &str)]) -> Self {
        self.reply_headers = header_map(pairs);
        self
    }

    pub(crate) fn with_failure_headers(mut self, pairs: &[(&str, &str)]) -> Self {
        for (name, value) in pairs {
            self.failure_headers
                .insert((*name).to_owned(), (*value).to_owned());
        }
        self
    }

    pub(crate) fn calls(&self) -> Vec<RecordedCall> {
        locked(&self.calls).clone()
    }
}

fn exception_for(failure: &PreCallFailure, headers: &BTreeMap<String, String>) -> ProxyException {
    match failure {
        PreCallFailure::Proxy(inner) => {
            let mut exception = inner.as_ref().clone();
            exception.headers = headers.clone();
            exception
        }
        PreCallFailure::RateLimited(limited) => ProxyException::new(ProxyExceptionInit {
            message: limited.message.clone(),
            error_type: String::from("rate_limit_error"),
            param: None,
            code: ExceptionCode::Status(429),
            headers: headers.clone(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        }),
        PreCallFailure::Http { status, detail } => ProxyException::new(ProxyExceptionInit {
            message: detail.to_string(),
            error_type: String::from("invalid_request_error"),
            param: None,
            code: ExceptionCode::Status(i64::from(*status)),
            headers: headers.clone(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        }),
    }
}

#[async_trait]
impl VectorFileProcessing for Processor {
    async fn process(&self, call: VectorFileCall<'_>) -> Result<VectorFileReply, PreCallFailure> {
        locked(&self.calls).push(RecordedCall {
            data: call.data.clone(),
            route_type: call.route_type,
            model: call.model.map(str::to_owned),
            settings: call.settings.clone(),
        });
        if let Some(failure) = &self.failure {
            return Err(failure.clone());
        }
        Ok(VectorFileReply {
            headers: self.reply_headers.clone(),
            body: self.reply.clone(),
        })
    }

    async fn handle_exception(
        &self,
        failure: PreCallFailure,
        _data: &JsonObject,
        _key: &UserAPIKeyAuth,
    ) -> ProxyException {
        exception_for(&failure, &self.failure_headers)
    }
}

pub(crate) fn proxy_failure(message: &str, error_type: &str, code: u16) -> Box<ProxyException> {
    Box::new(ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: error_type.to_owned(),
        param: None,
        code: ExceptionCode::Status(i64::from(code)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    }))
}

pub(crate) fn rate_limited_failure(message: &str) -> Box<ProxyRateLimitError> {
    let limited = ProxyRateLimitError::new(ProxyRateLimitErrorInit {
        detail: serde_json::Value::String(message.to_owned()),
        headers: None,
        category: None,
        rate_limit_type: None,
        model: None,
        llm_provider: None,
    })
    .expect("the fixture detail is a rate limit payload");
    Box::new(limited)
}

pub(crate) struct Setup {
    pub(crate) catalog: Option<Catalog>,
    pub(crate) grants: Grants,
    pub(crate) checker: Option<Arc<dyn ManagedResourceAccessChecker>>,
    pub(crate) require_managed_files: bool,
    pub(crate) registry: Option<Vec<LiteLlmManagedVectorStore>>,
    pub(crate) processor: Arc<Processor>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            catalog: None,
            grants: Grants::default(),
            checker: None,
            require_managed_files: false,
            registry: None,
            processor: Arc::new(Processor::replying("{}")),
        }
    }
}

impl Setup {
    // every field named, since a ..Default::default() update hides which field gets what
    pub(crate) fn plain(processor: Arc<Processor>) -> Self {
        Self {
            catalog: None,
            grants: Grants::default(),
            checker: None,
            require_managed_files: false,
            registry: None,
            processor,
        }
    }
}

pub(crate) fn build(setup: Setup) -> Arc<VectorFileRoutesState<Catalog, Grants>> {
    let permissions: Arc<dyn ObjectPermissionLookup> = Arc::new(World);
    let teams: Arc<dyn TeamLoader> = Arc::new(World);
    let session_teams: Arc<dyn UiSessionTeams> = Arc::new(World);
    Arc::new(VectorFileRoutesState {
        catalog: setup.catalog.map(Arc::new),
        grants: Arc::new(setup.grants),
        managed_files: setup.checker,
        require_managed_files: setup.require_managed_files,
        registry: setup.registry.map(|stores| {
            Arc::new(VectorStoreRegistry {
                stores,
                clock: Arc::new(Utc::now),
                credentials: Arc::new(CredentialSnapshot::default()),
            })
        }),
        database: false,
        cache: Arc::new(NoCache),
        rows: Arc::new(NoRows),
        permissions,
        teams,
        session_teams,
        tables: Arc::new(Tables),
        processing: setup.processor,
        settings: settings(),
    })
}

pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Json,
}

pub(crate) fn header(reply: &Reply, name: &str) -> String {
    reply
        .headers
        .get(name)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned()
}

pub(crate) async fn call(
    state: &Arc<VectorFileRoutesState<Catalog, Grants>>,
    caller: Option<&AuthContext>,
    uri: &str,
) -> Reply {
    call_with(state, caller, uri, "", &[]).await
}

pub(crate) async fn call_with(
    state: &Arc<VectorFileRoutesState<Catalog, Grants>>,
    caller: Option<&AuthContext>,
    uri: &str,
    payload: &str,
    headers: &[(&str, &str)],
) -> Reply {
    let mut builder = Request::builder().method("GET").uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    if let Some(context) = caller {
        builder = builder.extension(context.clone());
    }
    let request = builder.body(Body::from(payload.to_owned())).unwrap();
    let response = routes(Arc::clone(state)).oneshot(request).await.unwrap();
    let status = response.status();
    let response_headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap();
    Reply {
        status,
        headers: response_headers,
        body,
    }
}
