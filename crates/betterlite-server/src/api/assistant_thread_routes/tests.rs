#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::future::{Future, ready};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_core::api::api_boundaries::ApiLimits;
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
use betterlite_openai::threads::records::{ThreadMessagePage, ThreadRecord};
use betterlite_server_base::auth_context::AuthContext;
use serde_json::Value;
use tower::ServiceExt as _;

use crate::api::assistant_dispatch::operation::AssistantOperation;
use crate::api::request_intake::IntakeCaller;
use crate::state::ServerState;

use super::error::CallFailure;
use super::ports::{
    FailureCall, HttpFailure, PrepareFailure, ThreadCall, ThreadCalls, ThreadHooks, ThreadOutcome,
    ThreadPrepare, ThreadReply,
};
use super::state::{ProductionCalls, ThreadRouteState};

const THREAD_BODY: &str = r#"{"id":"thread_a","object":"thread","created_at":1,"metadata":{}}"#;
const MESSAGE_BODY: &str = r#"{"id":"msg_a","object":"thread.message","thread_id":"thread_a","role":"user","content":[],"created_at":1}"#;
const PAGE_BODY: &str = r#"{"object":"list","data":[{"id":"msg_a","object":"thread.message","thread_id":"thread_a","role":"user","content":[],"created_at":1}],"has_more":false}"#;
const MASTER_KEY: &str = "secret-master-key";

const ASSISTANT_CONFIG: &str = "assistant_settings:\n  custom_llm_provider: openai\n  litellm_params:\n    api_base: https://mock.test/v1\n    api_key: sk-test\n";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    method: String,
    url: String,
    body: Json,
}

#[derive(Default)]
struct Recorder {
    seen: Mutex<Vec<Seen>>,
    replies: Mutex<VecDeque<(u16, String)>>,
}

impl Recorder {
    fn queue(&self, status: u16, body: &str) {
        self.replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back((status, String::from(body)));
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn next(&self) -> (u16, String) {
        self.replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or_else(|| (500, String::from("{}")))
    }
}

fn body_of(body: &RequestBody) -> Json {
    match body {
        RequestBody::Json(bytes) => serde_json::from_slice(bytes).unwrap_or(Json::Null),
        RequestBody::Empty | RequestBody::Bytes { .. } | RequestBody::Multipart { .. } => {
            Json::Null
        }
    }
}

impl AssistantsTransport for Recorder {
    fn send(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        let mut url = request.url.clone();
        merge_query(&mut url, &request.query);
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Seen {
                method: request.method.as_str().to_owned(),
                url: url.to_string(),
                body: body_of(&request.body),
            });
        let (status, body) = self.next();
        ready(Ok(UpstreamResponse {
            status,
            headers: HeaderMap::new(),
            body: body.into_bytes(),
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

fn server_state() -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(ASSISTANT_CONFIG)
    .expect("the assistant configuration loads");
    crate::routes::tests::state_for(&config)
}

// A recorded call list, and the answer the dispatcher would have produced for it.
enum Scripted {
    Reply(ThreadReply),
    Fail(CallFailure),
}

#[derive(Default)]
struct ScriptedCalls {
    calls: Mutex<Vec<(AssistantOperation, Option<String>, BTreeMap<String, Json>)>>,
    answers: Mutex<VecDeque<Scripted>>,
}

impl ScriptedCalls {
    fn push(&self, answer: Scripted) {
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(answer);
    }

    fn calls(&self) -> Vec<(AssistantOperation, Option<String>, BTreeMap<String, Json>)> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl ThreadCalls for ScriptedCalls {
    async fn call(&self, call: ThreadCall) -> Result<ThreadReply, CallFailure> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((call.operation, call.thread_id, call.data));
        match self
            .answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
        {
            Some(Scripted::Reply(reply)) => Ok(reply),
            Some(Scripted::Fail(failure)) => Err(failure),
            None => Err(CallFailure::plain(String::from("no scripted answer"))),
        }
    }
}

#[derive(Default)]
struct RecorderHooks {
    failures: Mutex<Vec<(String, JsonMap)>>,
    successes: Mutex<Vec<String>>,
    answer: Mutex<Option<(u16, String)>>,
}

impl RecorderHooks {
    fn answer(&self, status: u16, message: &str) {
        *self.answer.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((status, String::from(message)));
    }

    fn failures(&self) -> Vec<(String, JsonMap)> {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn successes(&self) -> Vec<String> {
        self.successes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl ThreadHooks for RecorderHooks {
    async fn failure(&self, call: FailureCall<'_>) -> Option<HttpFailure> {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((call.message.to_owned(), call.data.clone()));
        self.answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .map(|(status, message)| HttpFailure { status, message })
    }

    fn success(&self, call_id: &str) {
        self.successes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call_id.to_owned());
    }
}

enum Prepared {
    Body,
    Data(BTreeMap<String, Json>),
}

struct TestPrepare {
    prepared: Prepared,
    bodies: Mutex<Vec<Vec<u8>>>,
}

impl TestPrepare {
    fn body() -> Self {
        Self {
            prepared: Prepared::Body,
            bodies: Mutex::new(Vec::new()),
        }
    }

    fn data(fields: &[(&str, Json)]) -> Self {
        Self {
            prepared: Prepared::Data(data(fields)),
            bodies: Mutex::new(Vec::new()),
        }
    }

    fn bodies(&self) -> Vec<Vec<u8>> {
        self.bodies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ThreadPrepare for TestPrepare {
    fn decorate(
        &self,
        _caller: &IntakeCaller,
        body: &[u8],
    ) -> Result<BTreeMap<String, Json>, PrepareFailure> {
        self.bodies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(body.to_vec());
        match &self.prepared {
            Prepared::Body => object_data(body),
            Prepared::Data(fields) => Ok(fields.clone()),
        }
    }
}

// the request setup seam as B1103 runs it: an empty body is {}, any other value must be an object
fn object_data(body: &[u8]) -> Result<BTreeMap<String, Json>, PrepareFailure> {
    if body.is_empty() {
        return Ok(BTreeMap::new());
    }
    match serde_json::from_slice::<Json>(body) {
        Ok(Json::Object(fields)) => Ok(fields.into_iter().collect()),
        Ok(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | Err(_) => Err(PrepareFailure {
            status: 400,
            error_type: String::from("invalid_request_error"),
            param: None,
            message: String::from("the request data is not an object"),
        }),
    }
}

fn route_state(
    calls: Arc<dyn ThreadCalls>,
    prepare: Arc<TestPrepare>,
    hooks: Arc<RecorderHooks>,
    router_configured: bool,
) -> Arc<ThreadRouteState> {
    Arc::new(ThreadRouteState {
        calls,
        hooks,
        prepare,
        limits: ApiLimits::default(),
        timing: DetailedTiming::default(),
        router_configured,
    })
}

fn production(server: &Arc<ServerState>, recorder: &Arc<Recorder>) -> Arc<dyn ThreadCalls> {
    Arc::new(ProductionCalls::with_transport(
        Arc::clone(server),
        Arc::clone(recorder),
    ))
}

async fn send(
    state: Arc<ThreadRouteState>,
    method: &str,
    path: &str,
    body: Option<String>,
    auth: Option<AuthContext>,
) -> (StatusCode, HeaderMap, String) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, Body::from))
        .expect("the test request builds");
    if let Some(context) = auth {
        request.extensions_mut().insert(context);
    }
    let response = super::router_with(state)
        .oneshot(request)
        .await
        .expect("the route answers");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    (
        status,
        headers,
        String::from_utf8(bytes.to_vec()).expect("the body is UTF-8"),
    )
}

fn json_of(text: &str) -> Json {
    serde_json::from_str(text).expect("the fixture parses")
}

fn json_value(text: &str) -> Value {
    serde_json::from_str(text).expect("the response parses")
}

fn entry<'value>(body: &'value Value, name: &str) -> &'value Value {
    &body["error"][name]
}

fn assert_envelope(
    body: &str,
    expected_type: &str,
    expected_param: Option<&str>,
    expected_code: &str,
) {
    let parsed = json_value(body);
    assert_eq!(entry(&parsed, "type"), expected_type);
    match expected_param {
        Some(value) => assert_eq!(entry(&parsed, "param"), value),
        None => assert!(entry(&parsed, "param").is_null(), "{body}"),
    }
    assert_eq!(entry(&parsed, "code"), expected_code);
}

fn message(body: &str) -> String {
    String::from(
        entry(&json_value(body), "message")
            .as_str()
            .expect("a message"),
    )
}

fn text(value: &str) -> Json {
    Json::Text(String::from(value))
}

fn data(fields: &[(&str, Json)]) -> BTreeMap<String, Json> {
    fields
        .iter()
        .map(|(name, value)| (String::from(*name), value.clone()))
        .collect()
}

fn hidden(fields: &[(&str, Value)]) -> JsonMap {
    fields
        .iter()
        .map(|(name, value)| (String::from(*name), value.clone()))
        .collect()
}

fn message_page() -> ThreadMessagePage {
    serde_json::from_str(PAGE_BODY).expect("the page fixture parses")
}

fn thread_record() -> ThreadRecord {
    serde_json::from_str(THREAD_BODY).expect("the thread fixture parses")
}

fn reply(outcome: ThreadOutcome, hidden: JsonMap) -> Scripted {
    Scripted::Reply(ThreadReply { outcome, hidden })
}

fn recorded_region_auth() -> AuthContext {
    let fields: BTreeMap<String, JsonData> =
        serde_json::from_str(r#"{"api_key":"sk-test","allowed_model_region":"eu"}"#)
            .expect("the key fixture parses");
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key constructs");
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"user","roles":[],"auth_method":"api_key"}"#,
    )
    .expect("the principal fixture parses");
    principal.source_key = SourceKey(Some(key));
    AuthContext { principal }
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

#[tokio::test]
async fn thread_and_message_aliases() {
    let recorder = Arc::new(Recorder::default());
    for body in [THREAD_BODY, THREAD_BODY, THREAD_BODY, THREAD_BODY] {
        recorder.queue(200, body);
    }
    for body in [MESSAGE_BODY, MESSAGE_BODY, PAGE_BODY, PAGE_BODY] {
        recorder.queue(200, body);
    }
    let server = server_state();
    let state = route_state(
        production(&server, &recorder),
        Arc::new(TestPrepare::body()),
        Arc::new(RecorderHooks::default()),
        true,
    );
    for path in ["/v1/threads", "/threads"] {
        let (status, _, body) = send(
            Arc::clone(&state),
            "POST",
            path,
            Some(String::from("{}")),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let parsed = json_value(&body);
        assert_eq!(parsed["id"], "thread_a");
        assert_eq!(parsed["object"], "thread");
        assert_eq!(parsed["tool_resources"], Value::Null);
    }
    for path in ["/v1/threads/thread_a", "/threads/thread_a"] {
        let (status, _, body) = send(Arc::clone(&state), "GET", path, None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_value(&body)["tool_resources"], Value::Null);
    }
    for path in [
        "/v1/threads/thread_a/messages",
        "/threads/thread_a/messages",
    ] {
        let body =
            r#"{"content":"hello","role":"user","metadata":{"turn":"first"},"attachments":[]}"#;
        let (status, _, answer) = send(
            Arc::clone(&state),
            "POST",
            path,
            Some(String::from(body)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let parsed = json_value(&answer);
        assert_eq!(parsed["id"], "msg_a");
        assert_eq!(parsed["role"], "user");
        assert_eq!(parsed["thread_id"], "thread_a");
        assert_eq!(parsed["assistant_id"], Value::Null);
    }
    for path in [
        "/v1/threads/thread_a/messages",
        "/threads/thread_a/messages",
    ] {
        let (status, _, answer) = send(Arc::clone(&state), "GET", path, None, None).await;
        assert_eq!(status, StatusCode::OK);
        let parsed = json_value(&answer);
        assert_eq!(parsed["has_more"], Value::Bool(false));
        assert_eq!(parsed["data"][0]["id"], "msg_a");
    }
    let (status, _, _) = send(
        Arc::clone(&state),
        "GET",
        "/threads/folder/thread_a",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let missing = r#"{"content":"hello"}"#;
    let (status, _, answer) = send(
        Arc::clone(&state),
        "POST",
        "/v1/threads/thread_a/messages",
        Some(String::from(missing)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_envelope(&answer, "\"None\"", Some("\"None\""), "\"500\"");
    assert!(
        message(&answer).contains("missing 1 required positional argument: 'role'"),
        "{answer}"
    );

    let seen = recorder.seen();
    assert_eq!(seen.len(), 8);
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].url, "https://mock.test/v1/threads");
    assert_eq!(seen[0].body, json_of("{}"));
    assert_eq!(seen[2].method, "GET");
    assert_eq!(seen[2].url, "https://mock.test/v1/threads/thread_a");
    assert_eq!(seen[4].method, "POST");
    assert_eq!(
        seen[4].url,
        "https://mock.test/v1/threads/thread_a/messages"
    );
    assert_eq!(
        seen[4].body,
        json_of(
            r#"{"role":"user","content":"hello","metadata":{"turn":"first"},"attachments":[]}"#
        )
    );
    assert_eq!(seen[6].method, "GET");
    assert!(
        seen[6]
            .url
            .starts_with("https://mock.test/v1/threads/thread_a/messages?")
    );
    assert!(seen[6].url.contains("order=desc"));
    assert!(seen[6].url.contains("limit=20"));
}

#[tokio::test]
async fn create_thread_discards_body() {
    let recorder = Arc::new(Recorder::default());
    recorder.queue(200, THREAD_BODY);
    recorder.queue(200, THREAD_BODY);
    let prepare = Arc::new(TestPrepare::body());
    let server = server_state();
    let state = route_state(
        production(&server, &recorder),
        Arc::clone(&prepare),
        Arc::new(RecorderHooks::default()),
        true,
    );
    let supplied = r#"{"messages":[{"role":"user","content":"ignored"}],"metadata":{"tag":"ignored"},"tool_resources":{"code_interpreter":{"file_ids":["file_a"]}},"custom_llm_provider":"azure"}"#;
    let (status, _, _) = send(
        Arc::clone(&state),
        "POST",
        "/v1/threads",
        Some(String::from(supplied)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send(
        Arc::clone(&state),
        "POST",
        "/threads",
        Some(String::from("42")),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for body in prepare.bodies() {
        assert!(body.is_empty(), "the create body never reaches preparation");
    }
    let seen = recorder.seen();
    assert_eq!(seen.len(), 2);
    for request in &seen {
        assert_eq!(request.method, "POST");
        assert_eq!(request.url, "https://mock.test/v1/threads");
        assert_eq!(request.body, json_of("{}"));
    }
}

#[tokio::test]
async fn message_list_drops_query() {
    let recorder = Arc::new(Recorder::default());
    recorder.queue(200, PAGE_BODY);
    recorder.queue(200, THREAD_BODY);
    let server = server_state();
    let state = route_state(
        production(&server, &recorder),
        Arc::new(TestPrepare::body()),
        Arc::new(RecorderHooks::default()),
        true,
    );
    let query = "/v1/threads/thread_a/messages?limit=1&order=asc&after=msg_a&before=msg_z";
    let body = r#"{"limit":1,"order":"asc","after":"msg_a","before":"msg_z"}"#;
    let (status, _, answer) = send(
        Arc::clone(&state),
        "GET",
        query,
        Some(String::from(body)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_value(&answer)["has_more"], Value::Bool(false));
    let (status, _, _) = send(
        Arc::clone(&state),
        "GET",
        "/v1/threads/thread_a",
        Some(String::from(r#"{"thread_id":"other"}"#)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let seen = recorder.seen();
    assert_eq!(seen.len(), 2);
    assert!(
        seen[0]
            .url
            .starts_with("https://mock.test/v1/threads/thread_a/messages?")
    );
    assert!(seen[0].url.contains("order=desc"), "{}", seen[0].url);
    assert!(seen[0].url.contains("limit=20"), "{}", seen[0].url);
    assert!(!seen[0].url.contains("after="), "{}", seen[0].url);
    assert!(!seen[0].url.contains("before="), "{}", seen[0].url);
    assert!(!seen[0].url.contains("order=asc"), "{}", seen[0].url);
    assert_eq!(seen[1].url, "https://mock.test/v1/threads/thread_a");
}

#[tokio::test]
async fn message_body_and_path_collision() {
    let recorder = Arc::new(Recorder::default());
    let prepare = Arc::new(TestPrepare::body());
    let hooks = Arc::new(RecorderHooks::default());
    let server = server_state();
    let state = route_state(
        production(&server, &recorder),
        Arc::clone(&prepare),
        Arc::clone(&hooks),
        true,
    );
    for body in [
        r#"{"thread_id":"other","content":"hello"}"#,
        r#"{"thread_id":null,"content":"hello"}"#,
    ] {
        let (status, _, answer) = send(
            Arc::clone(&state),
            "POST",
            "/threads/thread_a/messages",
            Some(String::from(body)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_envelope(&answer, "\"None\"", Some("\"None\""), "\"500\"");
        assert!(
            message(&answer).contains("got multiple values for keyword argument 'thread_id'"),
            "{answer}"
        );
    }
    let (status, _, answer) = send(
        Arc::clone(&state),
        "POST",
        "/v1/threads/thread_a/messages",
        Some(String::from("{")),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        message(&answer),
        "unexpected end of data: line 1 column 2 (char 1)"
    );
    let (status, _, answer) = send(
        Arc::clone(&state),
        "POST",
        "/v1/threads/thread_a/messages",
        Some(String::new()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        message(&answer),
        "Input is a zero-length, empty document: line 1 column 1 (char 0)"
    );
    let (status, _, answer) = send(
        Arc::clone(&state),
        "POST",
        "/v1/threads/thread_a/messages",
        Some(String::from(r#"{"role": user}"#)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        message(&answer).contains("expected a JSON value"),
        "{answer}"
    );
    // the byte offset counts from the document start across the newlines serde reports
    let (status, _, answer) = send(
        Arc::clone(&state),
        "POST",
        "/v1/threads/thread_a/messages",
        Some(String::from("{\n\"a\":\n")),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        message(&answer),
        "unexpected end of data: line 3 column 1 (char 7)"
    );
    for body in ["null", "[]"] {
        let (status, _, answer) = send(
            Arc::clone(&state),
            "POST",
            "/v1/threads/thread_a/messages",
            Some(String::from(body)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_envelope(&answer, "\"invalid_request_error\"", None, "\"400\"");
    }
    assert_eq!(recorder.seen().len(), 0);
    let bodies = prepare.bodies();
    assert_eq!(bodies.len(), 4);
    assert_eq!(bodies[2], b"null");
    assert_eq!(bodies[3], b"[]");
    assert_eq!(hooks.failures().len(), 8);
}

#[tokio::test]
async fn thread_route_failure_envelopes() {
    let no_router = Arc::new(ScriptedCalls::default());
    let state = route_state(
        Arc::clone(&no_router) as Arc<dyn ThreadCalls>,
        Arc::new(TestPrepare::body()),
        Arc::new(RecorderHooks::default()),
        false,
    );
    let (status, _, answer) = send(
        Arc::clone(&state),
        "POST",
        "/v1/threads",
        Some(String::from("{}")),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        message(&answer),
        "{'error': 'No models configured on proxy'}"
    );
    assert_envelope(&answer, "\"None\"", Some("\"None\""), "\"500\"");
    assert!(no_router.calls().is_empty());

    let calls = Arc::new(ScriptedCalls::default());
    calls.push(Scripted::Fail(CallFailure::plain(String::from(
        "upstream exploded",
    ))));
    calls.push(Scripted::Fail(CallFailure {
        message: String::from("conflict"),
        kind: WireField::MISSING,
        param: WireField::MISSING,
        code: WireField::Text(String::from("409")),
        status: Some(502),
    }));
    calls.push(Scripted::Fail(CallFailure {
        message: String::from("bad gateway"),
        kind: WireField::MISSING,
        param: WireField::MISSING,
        code: WireField::MISSING,
        status: Some(502),
    }));
    calls.push(Scripted::Fail(CallFailure::plain(String::from(
        "plain failure",
    ))));
    let hooks = Arc::new(RecorderHooks::default());
    hooks.answer(403, "denied");
    let state = route_state(
        Arc::clone(&calls) as Arc<dyn ThreadCalls>,
        Arc::new(TestPrepare::body()),
        Arc::clone(&hooks),
        true,
    );
    let (status, _, answer) = send(
        Arc::clone(&state),
        "GET",
        "/v1/threads/thread_a",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(message(&answer), "denied");
    assert_envelope(&answer, "\"None\"", Some("\"None\""), "\"403\"");

    let (status, _, answer) = send(
        Arc::clone(&state),
        "GET",
        "/v1/threads/thread_a",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(message(&answer), "conflict");
    assert_envelope(&answer, "\"None\"", Some("\"None\""), "\"409\"");

    let (status, _, answer) = send(
        Arc::clone(&state),
        "GET",
        "/v1/threads/thread_a",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_envelope(&answer, "\"None\"", Some("\"None\""), "\"502\"");

    let (status, _, answer) = send(
        Arc::clone(&state),
        "GET",
        "/v1/threads/thread_a",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(message(&answer), "plain failure");
    assert_envelope(&answer, "\"None\"", Some("\"None\""), "\"500\"");

    // the SDK's mapped 404 carries code=null, so the handler's int() raises and the unhandled handler answers
    let recorder = Arc::new(Recorder::default());
    recorder.queue(
        404,
        r#"{"error":{"message":"not found","type":"invalid_request_error","param":null,"code":null}}"#,
    );
    let server = server_state();
    let state = route_state(
        production(&server, &recorder),
        Arc::new(TestPrepare::body()),
        Arc::new(RecorderHooks::default()),
        true,
    );
    let (status, _, answer) = send(
        Arc::clone(&state),
        "GET",
        "/v1/threads/thread_a",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        answer,
        r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
    );
}

#[tokio::test]
async fn thread_response_metadata() {
    let calls = Arc::new(ScriptedCalls::default());
    calls.push(reply(
        ThreadOutcome::Thread(Some(thread_record())),
        hidden(&[
            ("model_id", Value::String(String::from("deployment_a"))),
            ("cache_key", Value::String(String::from("cache_a"))),
            (
                "api_base",
                Value::String(String::from("https://provider.test/v1?key=secret")),
            ),
        ]),
    ));
    calls.push(reply(
        ThreadOutcome::Messages(Box::new(message_page())),
        hidden(&[
            ("model_id", Value::Null),
            ("cache_key", Value::String(String::new())),
            ("api_base", Value::Null),
        ]),
    ));
    let hooks = Arc::new(RecorderHooks::default());
    let state = route_state(
        Arc::clone(&calls) as Arc<dyn ThreadCalls>,
        Arc::new(TestPrepare::data(&[("litellm_call_id", text("call_123"))])),
        Arc::clone(&hooks),
        true,
    );
    let (status, headers, _) = send(
        Arc::clone(&state),
        "GET",
        "/v1/threads/thread_a",
        None,
        Some(recorded_region_auth()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, "x-litellm-model-id"),
        Some(String::from("deployment_a"))
    );
    assert_eq!(
        header(&headers, "x-litellm-cache-key"),
        Some(String::from("cache_a"))
    );
    assert_eq!(
        header(&headers, "x-litellm-model-region"),
        Some(String::from("eu"))
    );
    assert_eq!(
        header(&headers, "x-litellm-model-api-base"),
        Some(String::from("https://provider.test/v1"))
    );
    assert_eq!(
        header(&headers, "x-litellm-version"),
        Some(String::from(env!("CARGO_PKG_VERSION")))
    );
    assert_eq!(
        header(&headers, "x-litellm-call-id"),
        Some(String::from("call_123"))
    );
    assert_eq!(hooks.successes(), vec![String::from("call_123")]);
    assert!(hooks.failures().is_empty());

    let (status, headers, _) = send(
        Arc::clone(&state),
        "GET",
        "/v1/threads/thread_a",
        None,
        Some(recorded_region_auth()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header(&headers, "x-litellm-model-id"), None);
    assert_eq!(header(&headers, "x-litellm-cache-key"), None);
    assert_eq!(header(&headers, "x-litellm-model-api-base"), None);
    assert_eq!(
        header(&headers, "x-litellm-model-region"),
        Some(String::from("eu"))
    );

    // without a call id in the request data the success hook still runs, scheduled with an empty id
    let calls = Arc::new(ScriptedCalls::default());
    calls.push(reply(
        ThreadOutcome::Thread(Some(thread_record())),
        JsonMap::new(),
    ));
    let hooks = Arc::new(RecorderHooks::default());
    let state = route_state(
        Arc::clone(&calls) as Arc<dyn ThreadCalls>,
        Arc::new(TestPrepare::data(&[])),
        Arc::clone(&hooks),
        true,
    );
    let (status, _, _) = send(
        Arc::clone(&state),
        "GET",
        "/v1/threads/thread_a",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hooks.successes(), vec![String::new()]);
}

#[tokio::test]
async fn thread_routes_require_auth() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: secret-master-key\n")
    .expect("the auth configuration loads");
    let server = crate::routes::tests::state_for(&config);
    let application = crate::routes::router(
        server,
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    let aliases = [
        ("POST", "/v1/threads"),
        ("POST", "/threads"),
        ("GET", "/v1/threads/thread_a"),
        ("GET", "/threads/thread_a"),
        ("POST", "/v1/threads/thread_a/messages"),
        ("POST", "/threads/thread_a/messages"),
        ("GET", "/v1/threads/thread_a/messages"),
        ("GET", "/threads/thread_a/messages"),
    ];
    for (method, path) in aliases {
        let body = if method == "POST" {
            String::from("{}")
        } else {
            String::new()
        };
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::empty())
            .expect("the request builds");
        let response = application
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the body reads");
        let answer = String::from_utf8(bytes.to_vec()).expect("the body is UTF-8");
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{method} {path}: {answer}"
        );
        let parsed = json_value(&answer);
        assert_eq!(parsed["error"]["type"], "authentication_error", "{answer}");
        assert_eq!(parsed["error"]["param"], Value::Null, "{answer}");
        assert_eq!(parsed["error"]["code"], "401", "{answer}");

        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {MASTER_KEY}"))
            .body(Body::from(body))
            .expect("the request builds");
        let response = application
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers");
        assert_ne!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "a valid key authenticates {method} {path}"
        );
    }
}
