mod input;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use self::input::{Call, Caller, Input, Route};
use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request};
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
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_core::api::vector_endpoint_access::VectorEndpointTables;
use betterlite_core::api::vector_store_access::auth::ObjectPermissionLookup;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::managed_resource_rows::files::ManagedVectorStoresTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreIndexEndpoints;
use betterlite_openai::vector_stores::{file_endpoints, store_endpoints};
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::api::vector_file_routes::processing::{
    ProcessorSettings, VectorFileCall, VectorFileProcessing, VectorFileReply,
};
use betterlite_server::api::vector_file_routes::routes;
use betterlite_server::api::vector_file_routes::state::VectorFileRoutesState;
use betterlite_server::auth::auth_identity::AuthContext;
use betterlite_server::pre_call::failure::PreCallFailure;
use betterlite_server::pre_call::route_type::RouteType;
use chrono::Utc;
use indexmap::IndexMap;
use serde_json::{Value, json};
use tokio::runtime::Builder;
use tower::ServiceExt as _;

type Routes = VectorFileRoutesState<Catalog, Grants>;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|error| failure(error.to_string()))?;
        runtime.block_on(async {
            let mut answers: Vec<Value> = Vec::with_capacity(input.calls.len());
            for call in &input.calls {
                let request = request_for(call)?;
                let (state, processor) = build_state(call)?;
                answers.push(answer(state, &processor, request).await?);
            }
            Ok(json!(answers))
        })
    }
}

impl Call {
    fn uri(&self) -> String {
        let prefix = if self.alias { "/v1" } else { "" };
        match self.route {
            Route::List => with_query(
                format!("{prefix}/vector_stores/{}/files", self.vector_store_id),
                &self.query,
            ),
            Route::Retrieve => with_query(
                format!(
                    "{prefix}/vector_stores/{}/files/{}",
                    self.vector_store_id, self.file_id
                ),
                &self.query,
            ),
            Route::Content => with_query(
                format!(
                    "{prefix}/vector_stores/{}/files/{}/content",
                    self.vector_store_id, self.file_id
                ),
                &self.query,
            ),
        }
    }
}

fn with_query(path: String, query: &str) -> String {
    if query.is_empty() {
        return path;
    }
    format!("{path}?{query}")
}

fn request_for(call: &Call) -> Result<Request<Body>, Box<HelperError>> {
    let mut builder = Request::builder().method("GET").uri(call.uri());
    for (name, value) in &call.headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let payload = match &call.body {
        Some(value) => {
            Body::from(serde_json::to_vec(value).map_err(|error| failure(error.to_string()))?)
        }
        None => Body::empty(),
    };
    builder
        .extension(auth_context(&call.caller)?)
        .body(payload)
        .map_err(|error| failure(error.to_string()))
}

fn auth_context(caller: &Caller) -> Result<AuthContext, Box<HelperError>> {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    let user_id = caller
        .user_id
        .clone()
        .unwrap_or_else(|| String::from("oracle"));
    fields.insert(String::from("user_id"), JsonData::String(user_id));
    if let Some(team_id) = &caller.team_id {
        fields.insert(String::from("team_id"), JsonData::String(team_id.clone()));
    }
    if let Some(metadata) = &caller.metadata {
        fields.insert(String::from("metadata"), JsonData::Object(metadata.clone()));
    }
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields))
        .map_err(|error| failure(error.to_string()))?;
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"caller","auth_method":"api_key"}"#,
    )
    .map_err(|error| failure(error.to_string()))?;
    principal.source_key = SourceKey(Some(key));
    Ok(AuthContext { principal })
}

fn build_state(call: &Call) -> Result<(Arc<Routes>, Arc<Processor>), Box<HelperError>> {
    let processor = Arc::new(Processor::new(call)?);
    let world = Arc::new(World);
    let permissions: Arc<dyn ObjectPermissionLookup> = Arc::clone(&world);
    let teams: Arc<dyn TeamLoader> = Arc::clone(&world);
    let session_teams: Arc<dyn UiSessionTeams> = world;
    let registry = call.registry.as_ref().map(|stores| {
        Arc::new(VectorStoreRegistry {
            stores: stores.clone(),
            clock: Arc::new(Utc::now),
            credentials: Arc::new(CredentialSnapshot::default()),
        })
    });
    let processing: Arc<dyn VectorFileProcessing> = Arc::clone(&processor);
    let state = VectorFileRoutesState {
        catalog: None,
        grants: Arc::new(Grants),
        managed_files: None,
        require_managed_files: call.require_managed_files,
        registry,
        database: false,
        cache: Arc::new(NoCache),
        rows: Arc::new(NoRows),
        permissions,
        teams,
        session_teams,
        tables: Arc::new(Tables),
        processing,
        settings: settings(),
    };
    Ok((Arc::new(state), processor))
}

async fn answer(state: Arc<Routes>, processor: &Processor, request: Request<Body>) -> HelperResult {
    let response = routes(state)
        .oneshot(request)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let status = response.status().as_u16();
    let headers = headers_value(response.headers());
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|error| failure(error.to_string()))?;
    Ok(json!({
        "status": status,
        "body": body,
        "headers": headers,
        "processed": processor.recorded(),
    }))
}

fn headers_value(headers: &HeaderMap) -> Value {
    let mut values = serde_json::Map::new();
    for (name, value) in headers {
        if matches!(name.as_str(), "content-length" | "date" | "server") {
            continue;
        }
        if let Ok(text) = value.to_str() {
            values.insert(name.as_str().to_owned(), Value::String(text.to_owned()));
        }
    }
    Value::Object(values)
}

fn failure(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: String::from("Internal"),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}

#[derive(Clone)]
struct Recorded {
    data: JsonObject,
    route_type: RouteType,
    model: Option<String>,
    settings: ProcessorSettings,
}

struct Processor {
    reply: Json,
    headers: HeaderMap,
    calls: Mutex<Vec<Recorded>>,
}

impl Processor {
    fn new(call: &Call) -> Result<Self, Box<HelperError>> {
        let reply = match &call.reply {
            Some(value) => serde_json::from_value::<Json>(value.clone())
                .map_err(|error| failure(error.to_string()))?,
            None => Json::Object(JsonObject::new()),
        };
        let mut headers = HeaderMap::new();
        for (name, value) in &call.reply_headers {
            let header_name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| failure(error.to_string()))?;
            let header_value = HeaderValue::from_bytes(value.as_bytes())
                .map_err(|error| failure(error.to_string()))?;
            headers.insert(header_name, header_value);
        }
        Ok(Self {
            reply,
            headers,
            calls: Mutex::new(Vec::new()),
        })
    }

    fn recorded(&self) -> Value {
        let calls = locked(&self.calls);
        let values: Vec<Value> = calls.iter().map(recorded_value).collect();
        Value::Array(values)
    }
}

fn recorded_value(call: &Recorded) -> Value {
    let data = serde_json::to_value(&call.data).unwrap_or(Value::Null);
    let route_type: &'static str = <&'static str>::from(call.route_type);
    json!({
        "data": data,
        "route_type": route_type,
        "model": call.model.clone(),
        "settings": settings_value(&call.settings),
    })
}

fn settings_value(settings: &ProcessorSettings) -> Value {
    json!({
        "user_model": settings.user_model.clone(),
        "user_temperature": settings.user_temperature,
        "user_request_timeout": settings.user_request_timeout,
        "user_max_tokens": settings.user_max_tokens,
        "user_api_base": settings.user_api_base.clone(),
        "version": settings.version.clone(),
    })
}

fn settings() -> ProcessorSettings {
    ProcessorSettings {
        user_model: Some(String::from("settings-model")),
        user_temperature: Some(0.25),
        user_request_timeout: Some(30.0),
        user_max_tokens: Some(64),
        user_api_base: Some(String::from("https://settings.test")),
        version: Some(String::from("1.105.1")),
    }
}

fn locked<Slot>(slot: &Mutex<Slot>) -> MutexGuard<'_, Slot> {
    match slot.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[async_trait]
impl VectorFileProcessing for Processor {
    async fn process(&self, call: VectorFileCall<'_>) -> Result<VectorFileReply, PreCallFailure> {
        locked(&self.calls).push(Recorded {
            data: call.data.clone(),
            route_type: call.route_type,
            model: call.model.map(str::to_owned),
            settings: call.settings.clone(),
        });
        Ok(VectorFileReply {
            headers: self.headers.clone(),
            body: self.reply.clone(),
        })
    }

    async fn handle_exception(
        &self,
        _failure: PreCallFailure,
        _data: &JsonObject,
        _key: &UserAPIKeyAuth,
    ) -> ProxyException {
        ProxyException::new(ProxyExceptionInit {
            message: String::from("the scripted processor never fails"),
            error_type: String::from("internal_server_error"),
            param: None,
            code: ExceptionCode::Status(500),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        })
    }
}

#[derive(Default)]
struct Catalog;

impl CredentialSource for Catalog {
    type Error = ProxyException;

    fn credentials_with_provider(
        &self,
        _model_id: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, ProxyException> {
        Ok(None)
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

struct Grants;

#[async_trait]
impl ModelGrant<Catalog> for Grants {
    type Error = ProxyException;

    async fn authorize(&self, _request: &GrantRequest<'_, Catalog>) -> Result<(), ProxyException> {
        Ok(())
    }
}

struct Tables;

impl VectorEndpointTables for Tables {
    fn store_endpoints(&self, _config: VectorStoresConfigTag) -> VectorStoreIndexEndpoints {
        store_endpoints()
    }

    fn file_endpoints(&self, _config: VectorStoreFilesConfigTag) -> VectorStoreIndexEndpoints {
        file_endpoints()
    }
}

struct World;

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

struct NoCache;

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

struct NoRows;

#[async_trait]
impl ManagedVectorStoreRows for NoRows {
    async fn by_uuids(
        &self,
        _query: ManagedRowsQuery,
    ) -> Result<Vec<VectorStoreRow>, VectorStoreRowsFailure> {
        Ok(Vec::new())
    }
}
