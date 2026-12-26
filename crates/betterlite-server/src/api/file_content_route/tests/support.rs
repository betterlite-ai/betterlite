use std::collections::{BTreeMap, VecDeque};
use std::io::{Result as IoResult, Write};
use std::iter::once;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use betterlite_core::api::file_credentials::routing::{GrantRequest, ModelGrant};
use betterlite_core::api::file_routing_ids::ManagedResourceAccessChecker;
use betterlite_core::api::file_stream_logging::source::{
    AsyncByteSource, CloseCall, CloseResult, SourceFailure, StreamSource,
};
use betterlite_core::api::file_stream_logging::{FileContentStreamingResponse, FileStreamSetup};
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, FixedOffset, Utc};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::MakeWriter;

use super::super::ports::{
    BufferedReply, CatalogSlot, ContentHooks, ContentOpener, OpenCall, OpenFailure, OpenedContent,
    StreamHidden, StreamedReply,
};
use super::super::state::FileContentState;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::file_read_route::routes;
use crate::app::inference::route_pre_call::tests::standalone::Admission;
use crate::auth::auth_identity::AuthContext;
use crate::pre_call::failure::PreCallError;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::routes::tests::router;
use crate::routes::tests::state_for;

pub(crate) fn locked<Slot>(slot: &Mutex<Slot>) -> MutexGuard<'_, Slot> {
    match slot.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

pub(crate) fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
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

pub(crate) fn empty_key() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

#[derive(Default)]
pub(crate) struct Catalog {
    credentials: IndexMap<String, JsonObject>,
    pub(crate) rows: Vec<DeploymentRow>,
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

    // the production catalog keeps its api_key out of the credential JSON, so the fake does too
    fn credentials_with_provider(
        &self,
        model_id: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, ProxyException> {
        Ok(self.credentials.get(model_id).map(|credentials| {
            let mut fields = credentials.clone();
            fields.shift_remove("api_key");
            fields
        }))
    }

    fn provider_secret(&self, model_id: &str, _team_id: Option<&str>) -> Option<SecretString> {
        match self.credentials.get(model_id)?.get("api_key")? {
            Json::Text(text) => Some(SecretString::from(text.clone())),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        }
    }
}

// The catalog a test sets, answered to every request the way the production slot answers the installed router
pub(crate) struct SetCatalog<Held> {
    pub(crate) catalog: Option<Arc<Held>>,
}

impl<Held: Send + Sync> CatalogSlot<Held> for SetCatalog<Held> {
    fn current(&self) -> Option<Arc<Held>> {
        self.catalog.as_ref().map(Arc::clone)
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
        Ok(self.rows.clone())
    }

    fn resolved_model_info(&self, _model_id: &str) -> Result<Option<JsonObject>, ProxyException> {
        Ok(None)
    }
}

#[derive(Default)]
pub(crate) struct Grants {
    asked: Mutex<Vec<String>>,
}

impl Grants {
    pub(crate) fn asked(&self) -> Vec<String> {
        locked(&self.asked).clone()
    }
}

#[async_trait]
impl ModelGrant<Catalog> for Grants {
    type Error = ProxyException;

    async fn authorize(&self, request: &GrantRequest<'_, Catalog>) -> Result<(), ProxyException> {
        locked(&self.asked).push(request.model.to_owned());
        Ok(())
    }
}

pub(crate) struct Managed {
    pub(crate) allow: bool,
    asked: Mutex<Vec<String>>,
}

impl Managed {
    pub(crate) fn allowing(allow: bool) -> Self {
        Self {
            allow,
            asked: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn asked(&self) -> Vec<String> {
        locked(&self.asked).clone()
    }
}

#[async_trait]
impl ManagedResourceAccessChecker for Managed {
    async fn can_call_unified_file_id(
        &self,
        unified_file_id: &str,
        _principal: &Principal,
    ) -> bool {
        locked(&self.asked).push(unified_file_id.to_owned());
        self.allow
    }

    async fn can_call_unified_object_id(
        &self,
        _unified_object_id: &str,
        _principal: &Principal,
    ) -> bool {
        false
    }
}

#[derive(Clone)]
pub(crate) struct SeenPreCall {
    pub(crate) route_type: RouteType,
    pub(crate) data: JsonMap,
}

// the standalone step over the caller's key, wrapped so the test sees the route type and data the handler handed it
pub(crate) struct RecordingPreCall {
    inner: Admission,
    seen: Mutex<Vec<SeenPreCall>>,
    extras: Vec<(String, JsonValue)>,
}

impl RecordingPreCall {
    pub(crate) fn new(extras: Vec<(&str, JsonValue)>) -> Self {
        Self {
            inner: Admission(Arc::new(PreCallStep::<MessagesKey>::standalone(
                PreCallSettings::default(),
                Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
            ))),
            seen: Mutex::new(Vec::new()),
            extras: extras
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value))
                .collect(),
        }
    }

    pub(crate) fn seen(&self) -> Vec<SeenPreCall> {
        locked(&self.seen).clone()
    }
}

#[async_trait]
impl PreCall<UserAPIKeyAuth> for RecordingPreCall {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        locked(&self.seen).push(SeenPreCall {
            route_type: input.route_type,
            data: input.data.clone(),
        });
        let mut output = self.inner.pre_call(input).await?;
        for (name, value) in &self.extras {
            output.data.insert(name.clone(), value.clone());
        }
        Ok(output)
    }
}

#[derive(Clone)]
pub(crate) struct RecordedOpen {
    pub(crate) file_id: String,
    pub(crate) provider: String,
    pub(crate) stream: bool,
    pub(crate) data: JsonObject,
    pub(crate) trusted: bool,
    pub(crate) trusted_key: Option<String>,
}

pub(crate) struct RecordingOpener {
    replies: Mutex<VecDeque<Result<OpenedContent, OpenFailure>>>,
    calls: Mutex<Vec<RecordedOpen>>,
}

impl RecordingOpener {
    pub(crate) fn new() -> Self {
        Self {
            replies: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn replies(&self, replies: Vec<Result<OpenedContent, OpenFailure>>) {
        locked(&self.replies).extend(replies);
    }

    pub(crate) fn calls(&self) -> &Mutex<Vec<RecordedOpen>> {
        &self.calls
    }

    pub(crate) fn recorded(&self) -> Vec<RecordedOpen> {
        let mut recorded = Vec::new();
        for call in locked(&self.calls).drain(..) {
            recorded.push(call);
        }
        recorded
    }
}

#[async_trait]
impl ContentOpener for RecordingOpener {
    async fn open(&self, call: OpenCall) -> Result<OpenedContent, OpenFailure> {
        let trusted_key = call
            .trusted
            .as_ref()
            .and_then(|trusted| trusted.values.get("api_key"))
            .map(|key| key.expose_secret().to_owned());
        locked(&self.calls).push(RecordedOpen {
            file_id: call.file_id,
            provider: call.provider,
            stream: call.stream,
            data: call.data,
            trusted: call.trusted.is_some(),
            trusted_key,
        });
        locked(&self.replies)
            .pop_front()
            .unwrap_or_else(|| Err(OpenFailure::Failure(String::from("no reply queued"))))
    }
}

#[derive(Default)]
pub(crate) struct RecordingHooks {
    events: Mutex<Vec<String>>,
    failures: Mutex<Vec<JsonObject>>,
}

impl RecordingHooks {
    pub(crate) fn events(&self) -> Vec<String> {
        locked(&self.events).clone()
    }

    pub(crate) fn failures(&self) -> Vec<JsonObject> {
        locked(&self.failures).clone()
    }
}

#[async_trait]
impl ContentHooks for RecordingHooks {
    fn success_status(&self, call_id: &str) {
        locked(&self.events).push(format!("success:{call_id}"));
    }

    async fn post_call_failure(&self, data: &JsonObject, _auth: &UserAPIKeyAuth, error: &str) {
        locked(&self.events).push(format!("failure:{error}"));
        locked(&self.failures).push(data.clone());
    }
}

pub(crate) struct Fixture {
    pub(crate) state: Arc<FileContentState<Catalog, Grants>>,
    pub(crate) pre_call: Arc<RecordingPreCall>,
    pub(crate) opener: Arc<RecordingOpener>,
    pub(crate) hooks: Arc<RecordingHooks>,
    pub(crate) grants: Arc<Grants>,
}

pub(crate) fn fixture(
    catalog: Catalog,
    grants: Grants,
    require_managed_files: bool,
    managed: Option<Arc<Managed>>,
    extras: Vec<(&str, JsonValue)>,
) -> Fixture {
    let pre_call = Arc::new(RecordingPreCall::new(extras));
    let opener = Arc::new(RecordingOpener::new());
    let hooks = Arc::new(RecordingHooks::default());
    let shared_grants = Arc::new(grants);
    let state = Arc::new(FileContentState {
        catalog: Arc::new(SetCatalog {
            catalog: Some(Arc::new(catalog)),
        }),
        grants: Arc::clone(&shared_grants),
        opener: Arc::<RecordingOpener>::clone(&opener),
        hooks: Arc::<RecordingHooks>::clone(&hooks),
        pre_call: Arc::<RecordingPreCall>::clone(&pre_call),
        managed_files: managed.map(|checker| -> Arc<dyn ManagedResourceAccessChecker> { checker }),
        require_managed_files,
        request_body: RequestBodySettings::default(),
        limits: ApiLimits::default(),
        detailed_timing: DetailedTiming::default(),
        version: String::from("1.105.1"),
    });
    Fixture {
        state,
        pre_call,
        opener,
        hooks,
        grants: shared_grants,
    }
}

pub(crate) fn basic() -> Fixture {
    fixture(
        Catalog::default(),
        Grants::default(),
        false,
        None,
        Vec::new(),
    )
}

pub(crate) fn get(path: &str) -> Request<Body> {
    request("GET", path, Some("{}"), &[], None)
}

pub(crate) fn request(
    method: &str,
    path: &str,
    fields: Option<&str>,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request_body = Body::from(body.unwrap_or_default().to_owned());
    let mut built = builder.body(request_body).unwrap();
    if let Some(key_fields) = fields {
        built.extensions_mut().insert(context(key_fields));
    }
    // the server installs its tracker on every request; the route refuses a request without one
    built.extensions_mut().insert(TaskTracker::new());
    built
}

pub(crate) async fn send(fixture: &Fixture, request: Request<Body>) -> Response {
    routes(None, Arc::clone(&fixture.state))
        .oneshot(request)
        .await
        .unwrap()
}

pub(crate) async fn read(response: Response) -> (StatusCode, HeaderMap, Vec<u8>) {
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, headers, body.to_vec())
}

pub(crate) fn error_body(bytes: &[u8]) -> JsonValue {
    serde_json::from_slice(bytes).unwrap()
}

pub(crate) fn header(response_headers: &HeaderMap, name: &str) -> Option<String> {
    response_headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

pub(crate) struct FixedClock;

impl SuccessClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }
}

// an async byte source the test hands chunks to and watches for its close
pub(crate) struct FakeSource {
    chunks: VecDeque<Option<Result<Vec<u8>, SourceFailure>>>,
    closed: Arc<AtomicBool>,
}

impl FakeSource {
    pub(crate) fn new(chunks: Vec<Vec<u8>>, closed: Arc<AtomicBool>) -> Self {
        Self {
            chunks: chunks
                .into_iter()
                .map(|chunk| Some(Ok(chunk)))
                .chain(once(None))
                .collect(),
            closed,
        }
    }
}

#[async_trait]
impl AsyncByteSource for FakeSource {
    async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, SourceFailure>> {
        self.chunks.pop_front().flatten()
    }

    async fn aclose(&mut self) -> Option<CloseResult> {
        self.closed.store(true, Ordering::SeqCst);
        Some(Ok(()))
    }

    fn close(&mut self) -> CloseCall<'_> {
        CloseCall::Absent
    }
}

pub(crate) fn streamed_reply(
    texts: &[&str],
    headers: &[(&str, &str)],
) -> (StreamedReply, Arc<AtomicBool>) {
    streamed_reply_with(texts, headers, StreamHidden::default())
}

pub(crate) fn streamed_reply_with(
    texts: &[&str],
    headers: &[(&str, &str)],
    hidden: StreamHidden,
) -> (StreamedReply, Arc<AtomicBool>) {
    let closed = Arc::new(AtomicBool::new(false));
    let source = FakeSource::new(
        texts.iter().map(|text| text.as_bytes().to_vec()).collect(),
        Arc::clone(&closed),
    );
    let response = FileContentStreamingResponse::new(
        FileStreamSetup {
            source: StreamSource::Async(Box::new(source)),
            file_id: String::from("file-1"),
            model: None,
            custom_llm_provider: Some(String::from("openai")),
            logger: None,
        },
        Arc::new(FixedClock),
    );
    (
        StreamedReply {
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            response,
            hidden,
        },
        closed,
    )
}

// an async source whose first read reports the cancellation LiteLLM lets bypass its exception handler
pub(crate) struct CancellingSource {
    closed: Arc<AtomicBool>,
}

#[async_trait]
impl AsyncByteSource for CancellingSource {
    async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, SourceFailure>> {
        Some(Err(SourceFailure::Cancellation))
    }

    async fn aclose(&mut self) -> Option<CloseResult> {
        self.closed.store(true, Ordering::SeqCst);
        Some(Ok(()))
    }

    fn close(&mut self) -> CloseCall<'_> {
        CloseCall::Absent
    }
}

pub(crate) fn cancelled_reply() -> (StreamedReply, Arc<AtomicBool>) {
    let closed = Arc::new(AtomicBool::new(false));
    let response = FileContentStreamingResponse::new(
        FileStreamSetup {
            source: StreamSource::Async(Box::new(CancellingSource {
                closed: Arc::clone(&closed),
            })),
            file_id: String::from("file-1"),
            model: None,
            custom_llm_provider: Some(String::from("openai")),
            logger: None,
        },
        Arc::new(FixedClock),
    );
    (
        StreamedReply {
            headers: IndexMap::new(),
            response,
            hidden: StreamHidden::default(),
        },
        closed,
    )
}

pub(crate) fn buffered_reply(status: u16, headers: &[(&str, &str)], body: &[u8]) -> OpenedContent {
    OpenedContent::Buffered(
        Some(BufferedReply {
            status,
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            body: body.to_vec(),
        }),
        String::new(),
    )
}

// the route's tracing events, captured on the test thread so parallel suites never share a buffer
#[derive(Clone, Default)]
pub(crate) struct LogBuffer {
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl LogBuffer {
    pub(crate) fn text(&self) -> String {
        let bytes = locked(&self.bytes).clone();
        String::from_utf8(bytes).unwrap()
    }
}

impl Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
        locked(&self.bytes).extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> IoResult<()> {
        Ok(())
    }
}

impl<'writer> MakeWriter<'writer> for LogBuffer {
    type Writer = Self;

    fn make_writer(&'writer self) -> Self::Writer {
        self.clone()
    }
}

pub(crate) fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(Level::DEBUG)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}

pub(crate) fn encoded(text: &str) -> String {
    URL_SAFE_NO_PAD.encode(text)
}

// The routes build no router, so the config one goes in the handle the way startup installs it
pub(crate) fn production_app(config: &Config) -> Router {
    let state = state_for(config);
    let installed = state
        .shared
        .router
        .install_from_config(config, false, RouterConstruction::default())
        .unwrap();
    assert!(installed);
    router(state, Router::new(), Router::new())
}
