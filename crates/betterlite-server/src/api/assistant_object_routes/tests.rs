#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "the scenario helpers list every alias, ignored field and error conversion in one place"
)]

use std::collections::{BTreeMap, VecDeque};
use std::future::{Future, ready};
use std::io;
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
use super::hooks::ObjectHooks;
use super::objects::{
    AssistantObjects, DispatcherObjects, ObjectOperation, ObjectRecord, ObjectReply,
};
use super::routes;
use crate::auth::auth_identity::AuthContext;
use crate::routes::tests::router as full_router;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

const TEST_VERSION: &str = "0.0.0-test";

const MODEL_CONFIG: &str = "model_list:\n  - {model_name: object-model, litellm_params: {model: openai/object-upstream, api_base: 'http://127.0.0.1:9/v1', api_key: sk-deployment}}\n";

const ASSISTANT_CONFIG: &str = "model_list:\n  - {model_name: object-model, litellm_params: {model: openai/object-upstream}}\nassistant_settings:\n  custom_llm_provider: openai\n  litellm_params: {api_base: 'http://mock.test/v1', api_key: sk-assistant, max_retries: 0}\n";

const MASTER_CONFIG: &str = "general_settings:\n  master_key: sk-test-master\nmodel_list:\n  - {model_name: object-model, litellm_params: {model: openai/object-upstream, api_base: 'http://127.0.0.1:9/v1', api_key: sk-deployment}}\n";

// raises the buffering cap above the decoder's own 16 MiB json boundary
const LIMIT_CONFIG: &str = "model_list:\n  - {model_name: object-model, litellm_params: {model: openai/object-upstream, api_base: 'http://127.0.0.1:9/v1', api_key: sk-deployment}}\nassistant_settings:\n  custom_llm_provider: openai\n  litellm_params: {api_base: 'http://mock.test/v1', api_key: sk-assistant, max_retries: 0}\ngeneral_settings:\n  max_request_size_mb: 20\n";

// a buffering cap under the test body, so the route's own body read rejects before the decoder runs
const SMALL_BODY_CONFIG: &str = "general_settings:\n  max_request_size_mb: 0.001\n";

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

// an assistants SDK 500 whose body carries a param, which only the provider's own mapping reads
const SDK_FAILURE_BODY: &str = r#"{"error":{"message":"sdk boom","param":"p1"}}"#;

const SDK_FAILURE_ENVELOPE: &str = r#"{"error":{"message":"Error code: 500 - {\"error\":{\"message\":\"sdk boom\",\"param\":\"p1\"}}","type":"internal_server_error","param":"p1","code":"500"}}"#;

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
    api_key: Option<String>,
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
        let header = |name: &str| {
            request
                .headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        let authorization = header("authorization");
        let api_key = header("api-key");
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
                api_key,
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
    async fn post_call_failure_hook(
        &self,
        key: Option<&UserAPIKeyAuth>,
        data: &Json,
        exception: &HandledFailure,
    ) {
        let record = RecordedFailure {
            data: data.clone(),
            message: exception.message(),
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
    const fn read(method: &'static str, uri: &'exchange str) -> Self {
        Self {
            method,
            uri,
            body: None,
            authorization: None,
        }
    }

    #[must_use]
    const fn get(uri: &'exchange str) -> Self {
        Self::read("GET", uri)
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
        Self::read("DELETE", uri)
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

fn reply_record<T>(body: &str) -> T
where
    T: DeserializeOwned,
{
    serde_json::from_str(body).expect("the fixture record")
}

fn object_reply(hidden: &str) -> ObjectReply {
    let record = ObjectRecord::Object(reply_record(ASSISTANT_BODY));
    ObjectReply {
        record,
        hidden: hidden_map(hidden),
    }
}

fn page_reply(hidden: &str) -> ObjectReply {
    let record = ObjectRecord::Page(reply_record(PAGE_BODY));
    ObjectReply {
        record,
        hidden: hidden_map(hidden),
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

fn fields_failure(status: u16, code: WireField, message: &str) -> HandledFailure {
    raised(
        Some(status),
        WireField::Null,
        WireField::Null,
        code,
        message,
    )
}

fn provider_404() -> HandledFailure {
    fields_failure(404_u16, WireField::Null, "missing assistant")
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
    fields_failure(400_u16, WireField::Null, "null fields")
}

fn null_fields_write() -> HandledFailure {
    let code = WireField::Text(String::from("400"));
    fields_failure(400_u16, code, "null fields")
}

mod live_secrets;

include!("tests/cases.rs");
