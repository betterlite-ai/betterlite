#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::future::{Future, ready};
use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::assistant_read_delete::sdk_dispatch::NoSources;
use betterlite_core::api::request_destination::RequestData;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::envelope::WireField;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody, merge_query};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_openai::assistants::transport::AssistantsTransport;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::thread_runs::error::ThreadRunsError;
use betterlite_openai::thread_runs::stream::{RunChunks, RunStreamTransport};
use serde::de::DeserializeOwned;
use serde_json::Number;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::{MakeWriter, fmt};

use super::ObjectState;
use super::failure::{HandledFailure, RouteFailure};
use super::hooks::{FailureCall, ObjectHooks};
use super::objects::{
    AssistantObjects, DispatcherObjects, ObjectOperation, ObjectRecord, ObjectReply,
};
use super::routes;
use crate::auth::auth_identity::AuthContext;
use crate::routes::router as full_router;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

const TEST_VERSION: &str = "0.0.0-test";

const MODEL_CONFIG: &str = "model_list:\n  - {model_name: object-model, litellm_params: {model: openai/object-upstream, api_base: 'http://127.0.0.1:9/v1', api_key: sk-deployment}}\n";

const ASSISTANT_CONFIG: &str = "model_list:\n  - {model_name: object-model, litellm_params: {model: openai/object-upstream}}\nassistant_settings:\n  custom_llm_provider: openai\n  litellm_params: {api_base: 'http://mock.test/v1', api_key: sk-assistant, max_retries: 0}\n";

const MASTER_CONFIG: &str = "general_settings:\n  master_key: sk-test-master\nmodel_list:\n  - {model_name: object-model, litellm_params: {model: openai/object-upstream, api_base: 'http://127.0.0.1:9/v1', api_key: sk-deployment}}\n";

// raises the buffering cap above the decoder's own 16 MiB json boundary
const LIMIT_CONFIG: &str = "model_list:\n  - {model_name: object-model, litellm_params: {model: openai/object-upstream, api_base: 'http://127.0.0.1:9/v1', api_key: sk-deployment}}\nassistant_settings:\n  custom_llm_provider: openai\n  litellm_params: {api_base: 'http://mock.test/v1', api_key: sk-assistant, max_retries: 0}\ngeneral_settings:\n  max_request_size_mb: 20\n";

const MOCK_BASE: &str = "http://mock.test/v1";

const ASSISTANT_BODY: &str = r#"{"id":"asst_a","object":"assistant","created_at":1,"model":"gpt-4o-mini","name":"helper","instructions":"be brief","metadata":{"team":"demo"},"tools":[{"type":"code_interpreter"}]}"#;

const PAGE_BODY: &str = r#"{"object":"list","data":[{"id":"asst_a","object":"assistant","created_at":1,"model":"gpt-4o-mini","tools":[]}],"first_id":"asst_a","last_id":"asst_a","has_more":false}"#;

const DELETED_BODY: &str = r#"{"id":"asst_a","object":"assistant.deleted","deleted":true}"#;

const CREATE_BODY: &str = r#"{"model":"gpt-4o-mini","name":"helper","instructions":"be brief","tools":[{"type":"code_interpreter"}],"metadata":{"team":"demo"}}"#;

const CREATE_WITH_CALL_ID: &str = r#"{"model":"gpt-4o-mini","litellm_call_id":"call_a"}"#;

const PAGINATION_BODY: &str = r#"{"limit":1,"order":"asc","after":"asst_old","before":"asst_new","custom_llm_provider":"azure"}"#;

const DELETE_BODY: &str = r#"{"assistant_id":"other"}"#;

const HIDDEN: &str = r#"{"model_id":"deployment_a","cache_key":"cache_a","api_base":"https://provider.test/v1?token=secret"}"#;

const EMPTY_HIDDEN: &str = r#"{"model_id":null,"cache_key":"","api_base":null}"#;

const REQUIRED_PROVIDER: &str = "'custom_llm_provider' must be set. Either via:\n `Router(assistants_config={'custom_llm_provider': ..})` \nor\n `router.arun_thread(custom_llm_provider=..)`";

const NO_ROUTER_BODY: &str = r#"{"error":{"message":"{'error': 'No models configured on proxy'}","type":"None","param":"None","code":"500"}}"#;

const SANITIZED_BODY: &str =
    r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#;

const TEAPOT_BODY: &str =
    r#"{"error":{"message":"{'reason': 'teapot'}","type":"None","param":"None","code":"418"}}"#;

const PLAIN_500_BODY: &str =
    r#"{"error":{"message":"boom","type":"None","param":"None","code":"500"}}"#;

// ProxyException.__init__ rewrites a No-deployments message to code 429
const NO_DEPLOYMENTS_429_BODY: &str =
    r#"{"error":{"message":"No deployments available","type":"None","param":"None","code":"429"}}"#;

const NULL_404_LIST_BODY: &str =
    r#"{"error":{"message":"missing assistant","type":null,"param":null,"code":"404"}}"#;

const CALLBACK_502_BODY: &str =
    r#"{"error":{"message":"callback failed","type":"None","param":"None","code":"502"}}"#;

const CALLBACK_409_BODY: &str =
    r#"{"error":{"message":"callback failed","type":"None","param":"None","code":"409"}}"#;

const ABSENT_502_BODY: &str =
    r#"{"error":{"message":"absent code","type":"None","param":"None","code":"502"}}"#;

const NULL_FIELDS_BODY: &str =
    r#"{"error":{"message":"null fields","type":null,"param":null,"code":"400"}}"#;

const MISSING_BODY: &str = r#"{"error":{"message":"Authentication Error, No api key passed in.","type":"auth_error","param":"None","code":"401"}}"#;

const MALFORMED_BODY: &str = r#"{"error":{"message":"Authentication Error, Malformed API Key passed in. Ensure Key has `Bearer ` prefix.","type":"auth_error","param":"None","code":"401"}}"#;

const ALIASES: [(&str, &str); 6] = [
    ("GET", "/v1/assistants"),
    ("POST", "/v1/assistants"),
    ("DELETE", "/v1/assistants/asst_a"),
    ("GET", "/assistants"),
    ("POST", "/assistants"),
    ("DELETE", "/assistants/asst_a"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    method: String,
    url: String,
    authorization: Option<String>,
    body: Json,
}

#[derive(Default)]
struct Recorder {
    seen: Mutex<Vec<Seen>>,
    replies: Mutex<VecDeque<(u16, String)>>,
}

impl Recorder {
    fn queue(&self, status: u16, body: &str) {
        let reply = (status, body.to_owned());
        self.replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(reply);
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn next(&self) -> (u16, String) {
        let reply = self
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        reply.unwrap_or_else(|| (500_u16, String::from("{}")))
    }
}

impl AssistantsTransport for Recorder {
    fn send(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        let mut url = request.url.clone();
        merge_query(&mut url, &request.query);
        let authorization = request
            .headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = match &request.body {
            RequestBody::Json(bytes) => serde_json::from_slice(bytes).unwrap_or(Json::Null),
            RequestBody::Empty | RequestBody::Bytes { .. } | RequestBody::Multipart { .. } => {
                Json::Null
            }
        };
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Seen {
                method: request.method.as_str().to_owned(),
                url: url.to_string(),
                authorization,
                body,
            });
        let (status, response) = self.next();
        ready(Ok(UpstreamResponse {
            status,
            headers: HeaderMap::new(),
            body: response.into_bytes(),
        }))
    }
}

impl RunStreamTransport for Recorder {
    fn open(
        &self,
        _request: OutboundRequest,
    ) -> impl Future<Output = Result<RunChunks, ThreadRunsError>> + Send {
        ready(Err(ThreadRunsError::Status(500, Vec::new())))
    }
}

#[derive(Debug, Clone)]
struct Invocation {
    operation: ObjectOperation,
    data: RequestData,
    assistant_id: Option<String>,
}

struct ScriptedObjects {
    calls: Mutex<Vec<Invocation>>,
    answers: Mutex<VecDeque<Result<ObjectReply, HandledFailure>>>,
}

impl ScriptedObjects {
    fn replying(reply: ObjectReply) -> Self {
        let mut answers = VecDeque::new();
        answers.push_back(Ok(reply));
        Self {
            calls: Mutex::new(Vec::new()),
            answers: Mutex::new(answers),
        }
    }

    fn failing(failure: HandledFailure) -> Self {
        let mut answers = VecDeque::new();
        answers.push_back(Err(failure));
        Self {
            calls: Mutex::new(Vec::new()),
            answers: Mutex::new(answers),
        }
    }

    fn calls(&self) -> Vec<Invocation> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl AssistantObjects for ScriptedObjects {
    async fn call(
        &self,
        operation: ObjectOperation,
        data: &RequestData,
        assistant_id: Option<&str>,
    ) -> Result<ObjectReply, HandledFailure> {
        let invocation = Invocation {
            operation,
            data: data.clone(),
            assistant_id: assistant_id.map(str::to_owned),
        };
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(invocation);
        let answer = self
            .answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        answer.expect("the scripted answer")
    }
}

#[derive(Debug, Clone)]
struct RecordedFailure {
    data: Json,
    message: String,
    with_key: bool,
}

#[derive(Default)]
struct RecordingHooks {
    failures: Mutex<Vec<RecordedFailure>>,
    statuses: Mutex<Vec<(String, String)>>,
}

impl RecordingHooks {
    fn failures(&self) -> Vec<RecordedFailure> {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn statuses(&self) -> Vec<(String, String)> {
        self.statuses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl ObjectHooks for RecordingHooks {
    async fn post_call_failure_hook(&self, key: Option<&UserAPIKeyAuth>, call: FailureCall<'_>) {
        let record = RecordedFailure {
            data: call.data.clone(),
            message: call.exception.message(),
            with_key: key.is_some(),
        };
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record);
    }

    fn update_request_status(&self, call_id: &str, status: &str) {
        let entry = (call_id.to_owned(), status.to_owned());
        self.statuses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

#[derive(Clone, Copy)]
struct Exchange<'exchange> {
    method: &'exchange str,
    uri: &'exchange str,
    body: Option<&'exchange str>,
    authorization: Option<&'exchange str>,
}

impl<'exchange> Exchange<'exchange> {
    #[must_use]
    const fn get(uri: &'exchange str) -> Self {
        Self {
            method: "GET",
            uri,
            body: None,
            authorization: None,
        }
    }

    #[must_use]
    const fn post(uri: &'exchange str, body: &'exchange str) -> Self {
        Self {
            method: "POST",
            uri,
            body: Some(body),
            authorization: None,
        }
    }

    #[must_use]
    const fn delete(uri: &'exchange str) -> Self {
        Self {
            method: "DELETE",
            uri,
            body: None,
            authorization: None,
        }
    }

    #[must_use]
    const fn authorized(self, authorization: &'exchange str) -> Self {
        Self {
            method: self.method,
            uri: self.uri,
            body: self.body,
            authorization: Some(authorization),
        }
    }
}

#[derive(Default)]
struct Caller<'call> {
    server: Option<&'call Arc<ServerState>>,
    auth: Option<&'call AuthContext>,
    tasks: Option<&'call TaskTracker>,
}

impl<'call> Caller<'call> {
    #[must_use]
    const fn direct(server: &'call Arc<ServerState>) -> Self {
        Self {
            server: Some(server),
            auth: None,
            tasks: None,
        }
    }

    #[must_use]
    const fn authenticated(self, auth: &'call AuthContext) -> Self {
        Self {
            server: self.server,
            auth: Some(auth),
            tasks: self.tasks,
        }
    }

    #[must_use]
    const fn scheduled(self, tasks: &'call TaskTracker) -> Self {
        Self {
            server: self.server,
            auth: self.auth,
            tasks: Some(tasks),
        }
    }
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Captured {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

impl Captured {
    fn contents(&self) -> String {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        String::from_utf8(bytes).expect("the captured logs are UTF-8")
    }
}

fn capture_logs() -> (Captured, DefaultGuard) {
    let logs = Captured::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(Level::DEBUG)
        .with_writer(logs.clone())
        .finish();
    let guard = set_default(subscriber);
    (logs, guard)
}

fn load_config(text: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(text)
    .expect("the fixture config loads")
}

fn key(fields: &str) -> UserAPIKeyAuth {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).expect("the key fields");
    UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).expect("the key record")
}

fn auth_for(key: UserAPIKeyAuth) -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::ServiceAccount,
            subject: String::new(),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: Vec::new(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey(Some(key)),
        },
    }
}

fn object_state(
    objects: Arc<dyn AssistantObjects>,
    hooks: Arc<RecordingHooks>,
) -> Arc<ObjectState> {
    Arc::new(ObjectState {
        objects,
        hooks,
        version: String::from(TEST_VERSION),
        detailed_timing: DetailedTiming::default(),
        limits: ApiLimits::default(),
    })
}

fn dispatcher_objects(
    server: &Arc<ServerState>,
    recorder: &Arc<Recorder>,
) -> Arc<dyn AssistantObjects> {
    Arc::new(DispatcherObjects::<_, NoSources> {
        server: Arc::clone(server),
        transport: Arc::clone(recorder),
        sources: NoSources,
        limits: ApiLimits::default(),
    })
}

fn request_of(exchange: Exchange<'_>) -> Request<Body> {
    let mut request = Request::builder().method(exchange.method).uri(exchange.uri);
    if exchange.body.is_some() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(authorization) = exchange.authorization {
        request = request.header(header::AUTHORIZATION, authorization);
    }
    let body = Body::from(exchange.body.unwrap_or_default().to_owned());
    request.body(body).expect("the test request builds")
}

async fn respond(application: &Router, exchange: Exchange<'_>, caller: &Caller<'_>) -> Reply {
    let mut request = request_of(exchange);
    if let Some(server) = caller.server {
        request.extensions_mut().insert(Arc::clone(server));
    }
    if let Some(auth) = caller.auth {
        request.extensions_mut().insert(auth.clone());
    }
    if let Some(tasks) = caller.tasks {
        request.extensions_mut().insert(tasks.clone());
    }
    let response = application
        .clone()
        .oneshot(request)
        .await
        .expect("the request reaches the router");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body reads");
    Reply {
        status,
        headers,
        body: String::from_utf8(bytes.to_vec()).expect("a UTF-8 response body"),
    }
}

fn body_json(text: &str) -> Json {
    serde_json::from_str(text).expect("a JSON document")
}

fn text(value: &str) -> Json {
    let owned = value.to_owned();
    Json::Text(owned)
}

fn header_of(reply: &Reply, name: &str) -> Option<String> {
    let value = reply.headers.get(name)?;
    let rendered = value.to_str().ok()?;
    Some(rendered.to_owned())
}

fn error_field(reply: &Reply, field: &str) -> Json {
    let Json::Object(document) = body_json(&reply.body) else {
        panic!("the response body is an object");
    };
    let Some(Json::Object(error)) = document.get("error") else {
        panic!("the body carries an error object");
    };
    let value = error.get(field).expect("the error field is present");
    value.clone()
}

fn hidden_map(text: &str) -> JsonMap {
    serde_json::from_str(text).expect("the hidden params")
}

fn reply_record<T: DeserializeOwned>(body: &str) -> T {
    serde_json::from_str(body).expect("the fixture record")
}

fn object_reply(hidden: &str) -> ObjectReply {
    let record = ObjectRecord::Object(reply_record(ASSISTANT_BODY));
    let params = hidden_map(hidden);
    ObjectReply {
        record,
        hidden: params,
    }
}

fn page_reply(hidden: &str) -> ObjectReply {
    let record = ObjectRecord::Page(reply_record(PAGE_BODY));
    let params = hidden_map(hidden);
    ObjectReply {
        record,
        hidden: params,
    }
}

fn raised(
    status: Option<u16>,
    kind: WireField,
    param: WireField,
    code: WireField,
    message: &str,
) -> HandledFailure {
    let failure = RouteFailure {
        status,
        kind,
        param,
        code,
        message: message.to_owned(),
    };
    HandledFailure::Raised(failure)
}

fn http_failure(status: u16, reason: &str) -> HandledFailure {
    let mut detail = RequestData::new();
    detail.insert(String::from("reason"), Json::Text(reason.to_owned()));
    HandledFailure::Http {
        status,
        detail: Json::Object(detail),
    }
}

fn plain_failure() -> HandledFailure {
    HandledFailure::Raised(RouteFailure::plain(String::from("boom")))
}

fn no_deployments_failure() -> HandledFailure {
    HandledFailure::Raised(RouteFailure::plain(String::from(
        "No deployments available",
    )))
}

fn provider_404() -> HandledFailure {
    raised(
        Some(404_u16),
        WireField::Null,
        WireField::Null,
        WireField::Null,
        "missing assistant",
    )
}

fn callback_409() -> HandledFailure {
    raised(
        Some(502_u16),
        WireField::MISSING,
        WireField::MISSING,
        WireField::Text(String::from("409")),
        "callback failed",
    )
}

fn absent_code() -> HandledFailure {
    raised(
        Some(502_u16),
        WireField::MISSING,
        WireField::MISSING,
        WireField::MISSING,
        "absent code",
    )
}

fn null_fields() -> HandledFailure {
    raised(
        Some(400_u16),
        WireField::Null,
        WireField::Null,
        WireField::Null,
        "null fields",
    )
}

fn null_fields_write() -> HandledFailure {
    raised(
        Some(400_u16),
        WireField::Null,
        WireField::Null,
        WireField::Text(String::from("400")),
        "null fields",
    )
}

#[tokio::test]
async fn assistant_object_aliases() {
    assert_listing_aliases().await;
    assert_creating_aliases().await;
    assert_deleting_aliases().await;
}

async fn assert_listing_aliases() {
    let server = state_for(&load_config(ASSISTANT_CONFIG));
    let recorder = Arc::new(Recorder::default());
    recorder.queue(200, PAGE_BODY);
    recorder.queue(200, PAGE_BODY);
    let objects = dispatcher_objects(&server, &recorder);
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    for uri in ["/v1/assistants", "/assistants"] {
        let reply = respond(&application, Exchange::get(uri), &Caller::direct(&server)).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(body_json(&reply.body), body_json(PAGE_BODY));
    }
    let seen = recorder.seen();
    assert_eq!(seen.len(), 2);
    for request in seen {
        assert_eq!(request.method, "GET");
        assert_eq!(
            request.url,
            format!("{MOCK_BASE}/assistants?limit=20&order=desc")
        );
        assert_eq!(
            request.authorization.as_deref(),
            Some("Bearer sk-assistant")
        );
    }
}

async fn assert_creating_aliases() {
    let server = state_for(&load_config(ASSISTANT_CONFIG));
    let recorder = Arc::new(Recorder::default());
    recorder.queue(200, ASSISTANT_BODY);
    recorder.queue(200, ASSISTANT_BODY);
    let objects = dispatcher_objects(&server, &recorder);
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    for uri in ["/v1/assistants", "/assistants"] {
        let exchange = Exchange::post(uri, CREATE_BODY);
        let reply = respond(&application, exchange, &Caller::direct(&server)).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(body_json(&reply.body), body_json(ASSISTANT_BODY));
    }
    let seen = recorder.seen();
    assert_eq!(seen.len(), 2);
    for request in seen {
        assert_eq!(request.method, "POST");
        assert_eq!(request.url, format!("{MOCK_BASE}/assistants"));
        assert_eq!(
            request.authorization.as_deref(),
            Some("Bearer sk-assistant")
        );
        assert_eq!(request.body, body_json(CREATE_BODY));
    }
}

async fn assert_deleting_aliases() {
    let server = state_for(&load_config(ASSISTANT_CONFIG));
    let recorder = Arc::new(Recorder::default());
    recorder.queue(200, DELETED_BODY);
    recorder.queue(200, DELETED_BODY);
    recorder.queue(200, DELETED_BODY);
    let objects = dispatcher_objects(&server, &recorder);
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    for uri in [
        "/v1/assistants/asst_a",
        "/assistants/asst_a",
        "/assistants/folder/asst_a",
    ] {
        let reply = respond(
            &application,
            Exchange::delete(uri),
            &Caller::direct(&server),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(body_json(&reply.body), body_json(DELETED_BODY));
    }
    let seen = recorder.seen();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].url, format!("{MOCK_BASE}/assistants/asst_a"));
    assert_eq!(seen[1].url, format!("{MOCK_BASE}/assistants/asst_a"));
    // the catch-all keeps the slash in the identifier, and the SDK quotes it into one segment
    assert_eq!(
        seen[2].url,
        format!("{MOCK_BASE}/assistants/folder%2Fasst_a")
    );
    for request in seen {
        assert_eq!(request.method, "DELETE");
        assert_eq!(request.body, Json::Null);
    }
}

#[tokio::test]
async fn assistant_list_ignores_pagination() {
    assert_list_ignores_query_and_body().await;
    assert_delete_ignores_body().await;
}

async fn assert_list_ignores_query_and_body() {
    let server = state_for(&load_config(ASSISTANT_CONFIG));
    let recorder = Arc::new(Recorder::default());
    recorder.queue(200, PAGE_BODY);
    let objects = dispatcher_objects(&server, &recorder);
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    let exchange = Exchange {
        method: "GET",
        uri: "/assistants?limit=1&order=asc&after=asst_old&before=asst_new",
        body: Some(PAGINATION_BODY),
        authorization: None,
    };
    let reply = respond(&application, exchange, &Caller::direct(&server)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(body_json(&reply.body), body_json(PAGE_BODY));
    let seen = recorder.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].url,
        format!("{MOCK_BASE}/assistants?limit=20&order=desc")
    );
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some("Bearer sk-assistant")
    );
}

async fn assert_delete_ignores_body() {
    let server = state_for(&load_config(ASSISTANT_CONFIG));
    let recorder = Arc::new(Recorder::default());
    recorder.queue(200, DELETED_BODY);
    let objects = dispatcher_objects(&server, &recorder);
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    let exchange = Exchange {
        method: "DELETE",
        uri: "/v1/assistants/asst_a",
        body: Some(DELETE_BODY),
        authorization: None,
    };
    let reply = respond(&application, exchange, &Caller::direct(&server)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(body_json(&reply.body), body_json(DELETED_BODY));
    let seen = recorder.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].url, format!("{MOCK_BASE}/assistants/asst_a"));
}

#[tokio::test]
async fn assistant_body_failure() {
    assert_decode_failure(Some("{")).await;
    assert_decode_failure(Some("")).await;
    assert_non_object_failure(
        "[]",
        Json::List(Vec::new()),
        "pop expected at most 1 argument, got 2",
    )
    .await;
    assert_non_object_failure(
        "null",
        Json::Null,
        "'NoneType' object has no attribute 'pop'",
    )
    .await;
    assert_non_object_failure(
        "1",
        Json::Number(Number::from(1_u8)),
        "'int' object has no attribute 'pop'",
    )
    .await;
    assert_non_object_failure(
        "1.5",
        Json::Number(Number::from_f64(1.5_f64).expect("a finite float")),
        "'float' object has no attribute 'pop'",
    )
    .await;
    assert_body_limit().await;
}

async fn assert_body_limit() {
    let server = state_for(&load_config(LIMIT_CONFIG));
    let scripts = Arc::new(ScriptedObjects::replying(page_reply("{}")));
    let objects: Arc<dyn AssistantObjects> = scripts.clone();
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    let payload = format!("\"{}\"", "a".repeat(16 * 1024 * 1024 + 8));
    let exchange = Exchange {
        method: "POST",
        uri: "/v1/assistants",
        body: Some(&payload),
        authorization: None,
    };
    let reply = respond(&application, exchange, &Caller::direct(&server)).await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error_field(&reply, "type"), text("invalid_request_error"));
    assert_eq!(error_field(&reply, "param"), text("body"));
    assert_eq!(error_field(&reply, "code"), text("request_too_large"));
    assert!(scripts.calls().is_empty());
}

async fn assert_decode_failure(body: Option<&str>) {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::replying(page_reply("{}")));
    let objects: Arc<dyn AssistantObjects> = scripts.clone();
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, Arc::clone(&hooks)));
    let context = auth_for(key(r#"{"api_key":"sk-valid"}"#));
    let exchange = Exchange {
        method: "POST",
        uri: "/v1/assistants",
        body,
        authorization: None,
    };
    let caller = Caller::direct(&server).authenticated(&context);
    let reply = respond(&application, exchange, &caller).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_field(&reply, "type"), text("None"));
    assert_eq!(error_field(&reply, "param"), text("None"));
    assert_eq!(error_field(&reply, "code"), text("500"));
    let recorded = hooks.failures();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].data, Json::Object(RequestData::new()));
    assert!(recorded[0].with_key);
    let Json::Text(message) = error_field(&reply, "message") else {
        panic!("the failure message is text");
    };
    assert_eq!(message, recorded[0].message);
    assert!(message.starts_with("the assistant body is not JSON:"));
    assert!(scripts.calls().is_empty());
}

async fn assert_non_object_failure(body: &str, decoded: Json, message: &str) {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::replying(page_reply("{}")));
    let objects: Arc<dyn AssistantObjects> = scripts.clone();
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, Arc::clone(&hooks)));
    let context = auth_for(key(r#"{"api_key":"sk-valid"}"#));
    let exchange = Exchange {
        method: "POST",
        uri: "/v1/assistants",
        body: Some(body),
        authorization: None,
    };
    let caller = Caller::direct(&server).authenticated(&context);
    let reply = respond(&application, exchange, &caller).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_field(&reply, "type"), text("None"));
    assert_eq!(error_field(&reply, "param"), text("None"));
    assert_eq!(error_field(&reply, "code"), text("500"));
    assert_eq!(error_field(&reply, "message"), text(message));
    let recorded = hooks.failures();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].data, decoded);
    assert!(recorded[0].with_key);
    assert!(scripts.calls().is_empty());
}

#[tokio::test]
async fn assistant_router_and_config_errors() {
    assert_no_router_requests().await;
    assert_required_provider().await;
    assert_http_exception().await;
    assert_plain_exception().await;
}

async fn assert_no_router_requests() {
    let server = state_for(&empty_config());
    let scripts = Arc::new(ScriptedObjects::replying(page_reply("{}")));
    let objects: Arc<dyn AssistantObjects> = scripts.clone();
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    let (logs, _guard) = capture_logs();
    let exchanges = [
        Exchange::get("/v1/assistants"),
        Exchange::post("/v1/assistants", "{}"),
        Exchange::delete("/v1/assistants/asst_a"),
    ];
    for exchange in exchanges {
        let reply = respond(&application, exchange, &Caller::direct(&server)).await;
        assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(reply.body, NO_ROUTER_BODY);
    }
    let captured = logs.contents();
    for operation in ["get_assistants", "create_assistant", "delete_assistant"] {
        let needle = format!("litellm.proxy.proxy_server.{operation}(): Exception occured -");
        assert_eq!(captured.matches(&needle).count(), 1, "{operation}");
    }
    assert_eq!(
        captured
            .matches("Traceback (most recent call last):")
            .count(),
        3
    );
    assert!(scripts.calls().is_empty());
}

async fn assert_required_provider() {
    let server = state_for(&load_config(MODEL_CONFIG));
    let recorder = Arc::new(Recorder::default());
    let objects = dispatcher_objects(&server, &recorder);
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    let reply = respond(
        &application,
        Exchange::get("/v1/assistants"),
        &Caller::direct(&server),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_field(&reply, "type"), text("None"));
    assert_eq!(error_field(&reply, "param"), text("None"));
    assert_eq!(error_field(&reply, "code"), text("500"));
    assert_eq!(error_field(&reply, "message"), text(REQUIRED_PROVIDER));
    assert!(recorder.seen().is_empty());
}

async fn assert_http_exception() {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::failing(http_failure(418, "teapot")));
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(scripts, hooks));
    let reply = respond(
        &application,
        Exchange::get("/v1/assistants"),
        &Caller::direct(&server),
    )
    .await;
    assert_eq!(reply.status, StatusCode::IM_A_TEAPOT);
    assert_eq!(reply.body, TEAPOT_BODY);
}

async fn assert_plain_exception() {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::failing(plain_failure()));
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(scripts, hooks));
    let reply = respond(
        &application,
        Exchange::get("/v1/assistants"),
        &Caller::direct(&server),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.body, PLAIN_500_BODY);
}

#[tokio::test]
async fn assistant_list_and_write_error_codes() {
    assert_provider_error_conversions().await;
    assert_callback_code_conversions().await;
    assert_absent_code_conversions().await;
    assert_null_field_conversions().await;
    assert_write_conversion(
        "POST",
        "/v1/assistants",
        no_deployments_failure(),
        StatusCode::TOO_MANY_REQUESTS,
        NO_DEPLOYMENTS_429_BODY,
    )
    .await;
    assert_list_conversion(
        plain_failure(),
        StatusCode::INTERNAL_SERVER_ERROR,
        PLAIN_500_BODY,
    )
    .await;
}

async fn assert_provider_error_conversions() {
    assert_list_conversion(provider_404(), StatusCode::NOT_FOUND, NULL_404_LIST_BODY).await;
    assert_write_conversion(
        "POST",
        "/v1/assistants",
        provider_404(),
        StatusCode::INTERNAL_SERVER_ERROR,
        SANITIZED_BODY,
    )
    .await;
    assert_write_conversion(
        "DELETE",
        "/v1/assistants/asst_a",
        provider_404(),
        StatusCode::INTERNAL_SERVER_ERROR,
        SANITIZED_BODY,
    )
    .await;
}

async fn assert_callback_code_conversions() {
    assert_list_conversion(callback_409(), StatusCode::BAD_GATEWAY, CALLBACK_502_BODY).await;
    assert_write_conversion(
        "POST",
        "/v1/assistants",
        callback_409(),
        StatusCode::CONFLICT,
        CALLBACK_409_BODY,
    )
    .await;
    assert_write_conversion(
        "DELETE",
        "/v1/assistants/asst_a",
        callback_409(),
        StatusCode::CONFLICT,
        CALLBACK_409_BODY,
    )
    .await;
}

async fn assert_absent_code_conversions() {
    assert_list_conversion(absent_code(), StatusCode::BAD_GATEWAY, ABSENT_502_BODY).await;
    assert_write_conversion(
        "POST",
        "/v1/assistants",
        absent_code(),
        StatusCode::BAD_GATEWAY,
        ABSENT_502_BODY,
    )
    .await;
}

async fn assert_null_field_conversions() {
    assert_list_conversion(null_fields(), StatusCode::BAD_REQUEST, NULL_FIELDS_BODY).await;
    assert_write_conversion(
        "POST",
        "/v1/assistants",
        null_fields_write(),
        StatusCode::BAD_REQUEST,
        NULL_FIELDS_BODY,
    )
    .await;
}

async fn assert_list_conversion(failure: HandledFailure, status: StatusCode, expected: &str) {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::failing(failure));
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(scripts, hooks));
    let reply = respond(
        &application,
        Exchange::get("/v1/assistants"),
        &Caller::direct(&server),
    )
    .await;
    assert_eq!(reply.status, status);
    assert_eq!(reply.body, expected);
}

async fn assert_write_conversion(
    method: &str,
    uri: &str,
    failure: HandledFailure,
    status: StatusCode,
    expected: &str,
) {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::failing(failure));
    let objects: Arc<dyn AssistantObjects> = scripts.clone();
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    let body = (method == "POST").then_some("{\"model\":\"gpt-4o-mini\"}");
    let exchange = Exchange {
        method,
        uri,
        body,
        authorization: None,
    };
    let reply = respond(&application, exchange, &Caller::direct(&server)).await;
    assert_eq!(reply.status, status);
    assert_eq!(reply.body, expected);
    let calls = scripts.calls();
    assert_eq!(calls.len(), 1);
    let wanted_operation = if method == "DELETE" {
        ObjectOperation::Delete
    } else {
        ObjectOperation::Create
    };
    assert_eq!(calls[0].operation, wanted_operation);
    let wanted_id = (method == "DELETE").then_some("asst_a");
    assert_eq!(calls[0].assistant_id.as_deref(), wanted_id);
}

#[tokio::test]
async fn assistant_headers_and_hooks() {
    assert_hidden_headers().await;
    assert_empty_hidden_omitted().await;
    assert_status_scheduling().await;
    assert_failure_hook_only().await;
}

async fn assert_hidden_headers() {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::replying(object_reply(HIDDEN)));
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(scripts, Arc::clone(&hooks)));
    let context = auth_for(key(r#"{"api_key":"sk-key","allowed_model_region":"eu"}"#));
    let caller = Caller::direct(&server).authenticated(&context);
    let reply = respond(&application, Exchange::get("/v1/assistants"), &caller).await;
    assert_eq!(reply.status, StatusCode::OK);
    for (name, expected) in [
        ("x-litellm-model-id", "deployment_a"),
        ("x-litellm-cache-key", "cache_a"),
        ("x-litellm-model-api-base", "https://provider.test/v1"),
        ("x-litellm-model-region", "eu"),
        ("x-litellm-version", TEST_VERSION),
    ] {
        assert_eq!(header_of(&reply, name).as_deref(), Some(expected), "{name}");
    }
    assert!(header_of(&reply, "x-litellm-call-id").is_none());
    // without a request call id the inline status job reports the empty string
    assert_eq!(
        hooks.statuses(),
        vec![(String::new(), String::from("success"))]
    );
    assert!(hooks.failures().is_empty());
}

async fn assert_empty_hidden_omitted() {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::replying(object_reply(EMPTY_HIDDEN)));
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(scripts, hooks));
    let context = auth_for(key(r#"{"api_key":"sk-key"}"#));
    let caller = Caller::direct(&server).authenticated(&context);
    let reply = respond(&application, Exchange::get("/v1/assistants"), &caller).await;
    assert_eq!(reply.status, StatusCode::OK);
    for name in [
        "x-litellm-model-id",
        "x-litellm-cache-key",
        "x-litellm-model-api-base",
    ] {
        assert!(header_of(&reply, name).is_none(), "{name}");
    }
}

async fn assert_status_scheduling() {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::replying(object_reply(HIDDEN)));
    let objects: Arc<dyn AssistantObjects> = scripts.clone();
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, Arc::clone(&hooks)));
    let context = auth_for(key(r#"{"api_key":"sk-key"}"#));
    let tasks = TaskTracker::new();
    let caller = Caller::direct(&server)
        .authenticated(&context)
        .scheduled(&tasks);
    let exchange = Exchange::post("/v1/assistants", CREATE_WITH_CALL_ID);
    let reply = respond(&application, exchange, &caller).await;
    tasks.close();
    tasks.wait().await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        header_of(&reply, "x-litellm-call-id").as_deref(),
        Some("call_a")
    );
    assert_eq!(
        hooks.statuses(),
        vec![(String::from("call_a"), String::from("success"))]
    );
    assert!(hooks.failures().is_empty());
    let calls = scripts.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].operation, ObjectOperation::Create);
    assert_eq!(calls[0].data.get("model"), Some(&text("gpt-4o-mini")));
    assert!(calls[0].assistant_id.is_none());
}

async fn assert_failure_hook_only() {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::failing(plain_failure()));
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(scripts, Arc::clone(&hooks)));
    let context = auth_for(key(r#"{"api_key":"sk-key"}"#));
    let caller = Caller::direct(&server).authenticated(&context);
    let reply = respond(&application, Exchange::get("/v1/assistants"), &caller).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let recorded = hooks.failures();
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].with_key);
    assert!(hooks.statuses().is_empty());
}

#[tokio::test]
async fn assistant_object_auth() {
    let server = state_for(&load_config(MASTER_CONFIG));
    let application = full_router(
        server,
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    assert_denied(&application, None, MISSING_BODY).await;
    assert_denied(&application, Some("Bearer "), MALFORMED_BODY).await;
    assert_master_reaches_handler(&application).await;
}

async fn assert_denied(application: &Router, authorization: Option<&str>, expected: &str) {
    for (method, uri) in ALIASES {
        let exchange = Exchange {
            method,
            uri,
            body: None,
            authorization,
        };
        let reply = respond(application, exchange, &Caller::default()).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
        assert_eq!(reply.body, expected);
    }
}

async fn assert_master_reaches_handler(application: &Router) {
    let exchange = Exchange::get("/v1/assistants").authorized("Bearer sk-test-master");
    let reply = respond(application, exchange, &Caller::default()).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_field(&reply, "type"), text("None"));
    assert_eq!(error_field(&reply, "param"), text("None"));
    assert_eq!(error_field(&reply, "code"), text("500"));
    assert_eq!(error_field(&reply, "message"), text(REQUIRED_PROVIDER));
}
