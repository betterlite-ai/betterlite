use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::get;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use betterlite_core::api::file_credentials::routing::{GrantRequest, ModelGrant};
use betterlite_core::api::file_provider_read::target::{FileListing, ReadAnswer};
use betterlite_core::api::file_read_route::ListedResponse;
use betterlite_core::api::file_routing_ids::ManagedResourceAccessChecker;
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::files::records::{FileObject, FilePage};
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;
use tower::ServiceExt as _;

use super::super::ports::{
    FileReadFailure, FileReadHooks, FileReadSdk, FileReadState, FileReply, ReadCall, ReadKey,
};
use super::super::{
    FILE_PATH, FILES_PATH, PROVIDER_FILE_PATH, PROVIDER_FILES_PATH, V1_FILE_PATH, V1_FILES_PATH,
    serve,
};
use crate::auth::auth_identity::AuthContext;
use crate::pass_through_logging::vertex_batch_logging::testing::logging_state;
use crate::pre_call::failure::PreCallError;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};

pub(super) const VERSION: &str = "1.105.1";
pub(super) const FILE: &str = r#"{"id":"f","object":"file","bytes":3,"created_at":1,"filename":"a.txt","purpose":"assistants"}"#;
pub(super) const SECOND: &str =
    r#"{"id":"g","object":"file","bytes":5,"created_at":2,"filename":"b.txt","purpose":"batch"}"#;
pub(super) const PAGE: &str = r#"{"object":"list","data":[{"id":"f","object":"file","bytes":3,"created_at":1,"filename":"a.txt","purpose":"assistants"}],"has_more":true,"first_id":"f","last_id":"f"}"#;
pub(super) const OWNERSHIP_UNAVAILABLE: &str =
    "Managed resource ownership validation is unavailable.";
pub(super) const RAW_FILE: &str = "Raw provider file ids cannot be used when require_managed_files is enabled in litellm_settings. Use the LiteLLM managed file id returned when the file was created.";

fn locked<Value>(slot: &Mutex<Value>) -> MutexGuard<'_, Value> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn file(text: &str) -> FileObject {
    serde_json::from_str(text).expect("the file fixture decodes")
}

pub(super) fn page(text: &str) -> FilePage {
    serde_json::from_str(text).expect("the page fixture decodes")
}

pub(super) fn encoded_file(file_id: &str, model: &str) -> String {
    format!(
        "file-{}",
        URL_SAFE_NO_PAD.encode(format!("litellm:{file_id};model,{model}"))
    )
}

pub(super) fn managed_id(payload: &str) -> String {
    URL_SAFE_NO_PAD.encode(format!("litellm_proxy:{payload}"))
}

pub(super) fn credentials(provider: &str, api_key: &str, api_base: &str) -> JsonObject {
    let mut fields = JsonObject::new();
    for (name, value) in [
        ("custom_llm_provider", provider),
        ("api_key", api_key),
        ("api_base", api_base),
        ("model", "gpt-4o"),
    ] {
        fields.insert(name.to_owned(), Json::Text(value.to_owned()));
    }
    fields
}

pub(super) fn catalog(pairs: &[(&str, JsonObject)]) -> Catalog {
    let mut catalog = Catalog::default();
    for (model, found) in pairs {
        catalog
            .credentials
            .insert((*model).to_owned(), found.clone());
    }
    catalog
}

pub(super) fn file_reply(file: FileObject) -> FileReply {
    FileReply {
        answer: ReadAnswer::File(Box::new(file)),
        hidden: JsonMap::new(),
    }
}

pub(super) fn listing_reply(listing: FileListing) -> FileReply {
    FileReply {
        answer: ReadAnswer::Listing(listing),
        hidden: JsonMap::new(),
    }
}

pub(super) fn hidden(pairs: &[(&str, &str)]) -> JsonMap {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), JsonValue::String((*value).to_owned())))
        .collect()
}

#[derive(Default)]
pub(super) struct Catalog {
    credentials: IndexMap<String, JsonObject>,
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
        Ok(self.credentials.keys().cloned().collect())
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
pub(super) struct Grants {
    denial: Option<ProxyException>,
    asked: Mutex<Vec<String>>,
}

impl Grants {
    pub(super) fn denying(exception: ProxyException) -> Self {
        Self {
            denial: Some(exception),
            asked: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn asked(&self) -> Vec<String> {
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

#[derive(Clone, Copy)]
pub(super) enum CheckerAccess {
    Allowed,
    Denied,
}

pub(super) struct Checker {
    access: CheckerAccess,
}

#[async_trait]
impl ManagedResourceAccessChecker for Checker {
    async fn can_call_unified_file_id(
        &self,
        _unified_file_id: &str,
        _principal: &Principal,
    ) -> bool {
        matches!(self.access, CheckerAccess::Allowed)
    }

    async fn can_call_unified_object_id(
        &self,
        _unified_object_id: &str,
        _principal: &Principal,
    ) -> bool {
        matches!(self.access, CheckerAccess::Allowed)
    }
}

type SdkReply = Result<Option<FileReply>, FileReadFailure>;

pub(super) struct Sdk {
    reply: Mutex<Option<SdkReply>>,
    calls: Mutex<Vec<ReadCall>>,
}

impl Default for Sdk {
    fn default() -> Self {
        Self {
            reply: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl Sdk {
    pub(super) fn replying(answer: Option<FileReply>) -> Self {
        Self::stored(Ok(answer))
    }

    pub(super) fn failing(error: FileReadFailure) -> Self {
        Self::stored(Err(error))
    }

    fn stored(reply: SdkReply) -> Self {
        let sdk = Self::default();
        *locked(&sdk.reply) = Some(reply);
        sdk
    }

    pub(super) fn answers(&self) -> Vec<ReadCall> {
        locked(&self.calls).clone()
    }
}

#[async_trait]
impl FileReadSdk for Sdk {
    async fn read(&self, call: &ReadCall) -> Result<Option<FileReply>, FileReadFailure> {
        locked(&self.calls).push(call.clone());
        locked(&self.reply).clone().unwrap_or(Ok(None))
    }
}

#[derive(Default)]
pub(super) struct Hooks {
    replacement: Mutex<Option<ListedResponse>>,
    successes: Mutex<Vec<String>>,
    failures: Mutex<Vec<String>>,
    statuses: Mutex<Vec<String>>,
}

impl Hooks {
    pub(super) fn replacing(response: ListedResponse) -> Self {
        let hooks = Self::default();
        *locked(&hooks.replacement) = Some(response);
        hooks
    }

    pub(super) fn successes(&self) -> Vec<String> {
        locked(&self.successes).clone()
    }

    pub(super) fn failures(&self) -> Vec<String> {
        locked(&self.failures).clone()
    }

    pub(super) fn statuses(&self) -> Vec<String> {
        locked(&self.statuses).clone()
    }
}

#[async_trait]
impl FileReadHooks for Hooks {
    async fn success(
        &self,
        data: &mut JsonMap,
        _response: &ListedResponse,
    ) -> Result<Option<ListedResponse>, FileReadFailure> {
        let call_id = data
            .get("litellm_call_id")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned();
        locked(&self.successes).push(call_id);
        Ok(locked(&self.replacement).clone())
    }

    async fn failure(&self, _data: &JsonMap, error: &FileReadFailure) {
        locked(&self.failures).push(failure_tag(error));
    }

    fn success_status(&self, call_id: &str) {
        locked(&self.statuses).push(call_id.to_owned());
    }
}

fn failure_tag(error: &FileReadFailure) -> String {
    match error {
        FileReadFailure::Status(status) => format!("status {}", status.status),
        FileReadFailure::Http { status, .. } => format!("http {status}"),
        FileReadFailure::Proxy(exception) => {
            format!("proxy {} {}", exception.error_type, exception.code)
        }
        FileReadFailure::Raised(message) => format!("raised {message}"),
    }
}

#[derive(Clone)]
pub(super) struct PreCallRecord {
    pub(super) route_type: RouteType,
    pub(super) version: Option<String>,
    pub(super) skip_guardrails: bool,
}

#[derive(Default)]
pub(super) struct PreCallFake {
    call_id: Mutex<Option<String>>,
    calls: Mutex<Vec<PreCallRecord>>,
}

impl PreCallFake {
    pub(super) fn with_call_id(call_id: &str) -> Self {
        let fake = Self::default();
        *locked(&fake.call_id) = Some(call_id.to_owned());
        fake
    }

    pub(super) fn calls(&self) -> Vec<PreCallRecord> {
        locked(&self.calls).clone()
    }
}

#[async_trait]
impl PreCall<ReadKey> for PreCallFake {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, ReadKey>,
    ) -> Result<PreCallOutput, PreCallError> {
        locked(&self.calls).push(PreCallRecord {
            route_type: input.route_type,
            version: input.version.map(str::to_owned),
            skip_guardrails: input.skip_guardrails,
        });
        let mut data = input.data;
        if let Some(call_id) = locked(&self.call_id).as_ref() {
            data.insert(
                String::from("litellm_call_id"),
                JsonValue::String(call_id.clone()),
            );
        }
        Ok(PreCallOutput {
            data,
            logging: logging_state().expect("the fixture logging state builds"),
        })
    }
}

pub(super) struct Setup {
    sdk: Arc<Sdk>,
    hooks: Arc<Hooks>,
    pre_call: Arc<PreCallFake>,
    catalog: Option<Arc<Catalog>>,
    grants: Arc<Grants>,
    checker: Option<Arc<Checker>>,
    require_managed_files: bool,
}

impl Setup {
    pub(super) fn new(sdk: Arc<Sdk>) -> Self {
        Self {
            sdk,
            hooks: Arc::new(Hooks::default()),
            pre_call: Arc::new(PreCallFake::default()),
            catalog: None,
            grants: Arc::new(Grants::default()),
            checker: None,
            require_managed_files: false,
        }
    }

    pub(super) fn with_catalog(mut self, catalog: Catalog) -> Self {
        self.catalog = Some(Arc::new(catalog));
        self
    }

    pub(super) fn with_grants(mut self, grants: Arc<Grants>) -> Self {
        self.grants = grants;
        self
    }

    pub(super) fn with_hooks(mut self, hooks: Arc<Hooks>) -> Self {
        self.hooks = hooks;
        self
    }

    pub(super) fn with_pre_call(mut self, pre_call: Arc<PreCallFake>) -> Self {
        self.pre_call = pre_call;
        self
    }

    pub(super) fn with_checker(mut self, access: CheckerAccess, require: bool) -> Self {
        self.checker = Some(Arc::new(Checker { access }));
        self.require_managed_files = require;
        self
    }

    pub(super) fn requiring_managed_files(mut self) -> Self {
        self.require_managed_files = true;
        self
    }

    pub(super) fn state(self) -> Arc<FileReadState<Catalog, Grants>> {
        Arc::new(FileReadState {
            pre_call: self.pre_call,
            sdk: self.sdk,
            catalog: self.catalog,
            grants: self.grants,
            hooks: self.hooks,
            managed_files: self
                .checker
                .map(|checker| -> Arc<dyn ManagedResourceAccessChecker> { checker }),
            require_managed_files: self.require_managed_files,
            request_body: RequestBodySettings::default(),
            limits: ApiLimits::default(),
            detailed_timing: DetailedTiming::default(),
            version: String::from(VERSION),
        })
    }
}

pub(super) struct Reply {
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) body: JsonValue,
}

pub(super) fn caller() -> AuthContext {
    context(r#"{"api_key":"sk-test"}"#)
}

pub(super) fn context(fields: &str) -> AuthContext {
    let decoded: BTreeMap<String, JsonData> =
        serde_json::from_str(fields).expect("the key fixture is an object");
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).expect("the key builds");
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"caller","auth_method":"api_key"}"#,
    )
    .expect("the principal builds");
    principal.source_key = SourceKey(Some(key));
    AuthContext { principal }
}

pub(super) async fn call(
    state: &Arc<FileReadState<Catalog, Grants>>,
    caller: Option<&AuthContext>,
    uri: &str,
) -> Reply {
    call_with(state, caller, uri, "", &[]).await
}

pub(super) async fn call_with(
    state: &Arc<FileReadState<Catalog, Grants>>,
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
    let request = builder
        .body(Body::from(payload.to_owned()))
        .expect("the request builds");
    let response = Router::new()
        .route(FILES_PATH, get(serve::<Catalog, Grants>))
        .route(V1_FILES_PATH, get(serve::<Catalog, Grants>))
        .route(PROVIDER_FILES_PATH, get(serve::<Catalog, Grants>))
        .route(FILE_PATH, get(serve::<Catalog, Grants>))
        .route(V1_FILE_PATH, get(serve::<Catalog, Grants>))
        .route(PROVIDER_FILE_PATH, get(serve::<Catalog, Grants>))
        .with_state(Arc::clone(state))
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let response_headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    let body = serde_json::from_slice(&bytes).expect("the reply is JSON");
    Reply {
        status,
        headers: response_headers,
        body,
    }
}

pub(super) fn text(body: &JsonValue, pointer: &str) -> String {
    body.pointer(pointer)
        .and_then(JsonValue::as_str)
        .unwrap_or_else(|| panic!("{pointer} is not text in {body}"))
        .to_owned()
}

pub(super) fn number(body: &JsonValue, pointer: &str) -> i64 {
    body.pointer(pointer)
        .and_then(JsonValue::as_i64)
        .unwrap_or_else(|| panic!("{pointer} is not a number in {body}"))
}

pub(super) fn null_at(body: &JsonValue, pointer: &str) {
    assert_eq!(
        body.pointer(pointer).cloned(),
        Some(JsonValue::Null),
        "{pointer}"
    );
}

pub(super) fn header(reply: &Reply, name: &str) -> String {
    reply
        .headers
        .get(name)
        .unwrap_or_else(|| panic!("the response carries no {name} header"))
        .to_str()
        .expect("the header is text")
        .to_owned()
}

pub(super) fn assert_envelope(
    reply: &Reply,
    status: StatusCode,
    kind: &str,
    param: Option<&str>,
    code: &str,
) {
    assert_eq!(reply.status, status);
    assert_eq!(text(&reply.body, "/error/type"), kind);
    assert_eq!(text(&reply.body, "/error/code"), code);
    match param {
        Some(expected) => assert_eq!(text(&reply.body, "/error/param"), expected),
        None => null_at(&reply.body, "/error/param"),
    }
}
