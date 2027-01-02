#![cfg(test)]

use std::collections::BTreeMap;
use std::str::from_utf8;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::api::responses_poll_state::access::PollOwner;
use betterlite_core::api::responses_poll_state::cache::{PollingCache, PollingCacheError};
use betterlite_core::api::responses_poll_state::record::{PollRecord, PolledResponse};
use betterlite_core::api::responses_poll_state::store::{ResponsePollingStore, StoredPollState};
use betterlite_core::api::responses_poll_state::{DEFAULT_TTL, get_cache_key};
use betterlite_core::api::responses_read_routes::polling::PollingRouteStore;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::api::responses_shapes::DeleteResponseResult;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use indexmap::IndexMap;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, sleep, timeout};
use tower::ServiceExt as _;

use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::responses_read_routes::handler;
use crate::api::responses_read_routes::processor::{
    ProviderBody, ProviderOperation, ProviderOutcome, ResponsesProcessor, ServerProcessor,
};
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::auth::auth_identity::AuthContext;
use crate::pre_call::failure::PreCallError;
use crate::pre_call::rewrites::CliOverrides;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::routes::tests::state_for;
use crate::state::ServerState;

pub(super) const MODEL_BODY: &str = r#"{"model":"mock-model"}"#;
pub(super) const OVERRIDE_BODY: &str = r#"{"response_id":"resp_body","model":"mock-model"}"#;
pub(super) const GET_BODY: &str = r#"{"id":"resp_ok","model":"gpt-4o-mini","object":"response","created_at":1,"status":"completed","output":[]}"#;
pub(super) const CANCEL_BODY: &str = r#"{"id":"resp_cancelled","model":"gpt-4o-mini","object":"response","created_at":2,"status":"cancelled","output":[]}"#;
pub(super) const DELETE_BODY: &str = r#"{"id":"resp_deleted","object":"response","deleted":true}"#;
pub(super) const ITEMS_BODY: &str =
    r#"{"object":"list","data":[{"id":"item_1"}],"has_more":false}"#;
pub(super) const PROVIDER_BUSY: &str = r#"{"error":{"message":"provider busy","type":"provider_type","param":null,"code":"provider_code"}}"#;
pub(super) const DELETE_REJECTED: &str = r#"{"error":{"message":"bad request from provider","type":"provider_type","param":"response_id","code":"provider_code"}}"#;

pub(super) fn config(text: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(text)
    .expect("the test config")
}

// the router retries nothing, so each case answers from the one provider reply it scripts
fn live_config(base: &str) -> Config {
    let source = format!(
        "model_list:\n  - model_name: mock-model\n    litellm_params: {{model: openai/mock-model, api_base: '{base}', api_key: sk-upstream}}\ngeneral_settings:\n  master_key: sk-master\nrouter_settings:\n  num_retries: 0\n"
    );
    config(&source)
}

// the proxy builds llm_router from the model_list at startup, which state_for leaves out
pub(super) fn routed_state(source: &Config) -> Arc<ServerState> {
    let server = state_for(source);
    let installed = server
        .shared
        .router
        .install_from_config(&server.config, false, RouterConstruction::default())
        .expect("the router installs");
    assert!(installed, "the config has a model_list");
    server
}

pub(super) fn master_config() -> Config {
    config("general_settings:\n  master_key: sk-master\n")
}

pub(super) fn completion_default() -> ModelDefaults {
    ModelDefaults {
        completion_model: Some(String::from("mock-model")),
        image_generation_model: None,
        moderation_model: None,
    }
}

fn pre_call_settings(config: &Config, defaults: ModelDefaults) -> PreCallSettings {
    PreCallSettings {
        fallback_errors: config.sections.fallback_errors.clone(),
        pre_call: config.sections.pre_call.clone(),
        overrides: CliOverrides::default(),
        user_model: None,
        model_defaults: defaults,
    }
}

pub(super) fn read_state(
    server: &Arc<ServerState>,
    defaults: ModelDefaults,
    processor: Arc<dyn ResponsesProcessor>,
    polling: Arc<dyn PollingRouteStore>,
) -> (ResponsesReadState, Arc<RecordingPreCall>) {
    let mut state = ResponsesReadState::from_server(server);
    let recorder = RecordingPreCall::new(pre_call_settings(&server.config, defaults));
    let pre_call: Arc<dyn PreCall<MessagesKey>> = Arc::<RecordingPreCall>::clone(&recorder);
    state.pre_call = pre_call;
    state.processor = processor;
    state.polling = polling;
    (state, recorder)
}

pub(super) fn router_for(state: ResponsesReadState) -> Router {
    handler::router(Arc::new(state))
}

#[derive(Clone)]
pub(super) struct RecordedCall {
    pub(super) data: JsonMap,
    pub(super) route_type: RouteType,
    pub(super) version: Option<String>,
    pub(super) model: Option<String>,
}

pub(super) struct RecordingPreCall {
    inner: PreCallStep<MessagesKey>,
    calls: Mutex<Vec<RecordedCall>>,
}

impl RecordingPreCall {
    fn new(settings: PreCallSettings) -> Arc<Self> {
        Arc::new(Self {
            inner: PreCallStep::<MessagesKey>::standalone(
                settings,
                Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
            ),
            calls: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().expect("the pre-call log").clone()
    }
}

#[async_trait]
impl PreCall<MessagesKey> for RecordingPreCall {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, MessagesKey>,
    ) -> Result<PreCallOutput, PreCallError> {
        let recorded = RecordedCall {
            data: input.data.clone(),
            route_type: input.route_type,
            version: input.version.map(str::to_owned),
            model: input.model.map(str::to_owned),
        };
        self.calls.lock().expect("the pre-call log").push(recorded);
        <PreCallStep<MessagesKey> as PreCall<MessagesKey>>::pre_call(&self.inner, input).await
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FakeReply {
    Get,
    Delete,
    Cancel,
    Items,
}

pub(super) const fn operation_for(reply: FakeReply) -> ProviderOperation {
    match reply {
        FakeReply::Get => ProviderOperation::Get,
        FakeReply::Delete => ProviderOperation::Delete,
        FakeReply::Cancel => ProviderOperation::Cancel,
        FakeReply::Items => ProviderOperation::InputItems,
    }
}

pub(super) fn response_from(text: &str) -> ResponsesApiResponse {
    serde_json::from_str(text).expect("the response fixture")
}

pub(super) fn delete_from(text: &str) -> DeleteResponseResult {
    serde_json::from_str(text).expect("the delete fixture")
}

pub(super) fn items_from(text: &str) -> Json {
    serde_json::from_str(text).expect("the items fixture")
}

pub(super) fn parse_json(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("the JSON fixture")
}

pub(super) fn text_at(data: &JsonMap, name: &str) -> Option<String> {
    match data.get(name) {
        Some(JsonValue::String(text)) => Some(text.clone()),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        )
        | None => None,
    }
}

#[derive(Clone)]
pub(super) struct RecordedProviderCall {
    pub(super) operation: ProviderOperation,
    pub(super) data: JsonMap,
}

pub(super) struct FakeProcessor {
    reply: FakeReply,
    calls: Mutex<Vec<RecordedProviderCall>>,
}

impl FakeProcessor {
    pub(super) fn new(reply: FakeReply) -> Arc<Self> {
        Arc::new(Self {
            reply,
            calls: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn calls(&self) -> Vec<RecordedProviderCall> {
        self.calls.lock().expect("the processor log").clone()
    }
}

#[async_trait]
impl ResponsesProcessor for FakeProcessor {
    async fn invoke(
        &self,
        operation: ProviderOperation,
        data: JsonMap,
        _auth: &UserAPIKeyAuth,
        _logging: &Arc<Mutex<LoggingState>>,
    ) -> Result<ProviderOutcome, LlmApiFailure> {
        self.calls
            .lock()
            .expect("the processor log")
            .push(RecordedProviderCall { operation, data });
        let body = match self.reply {
            FakeReply::Get => ProviderBody::Response(Box::new(response_from(GET_BODY))),
            FakeReply::Delete => ProviderBody::Delete(delete_from(DELETE_BODY)),
            FakeReply::Cancel => ProviderBody::Response(Box::new(response_from(CANCEL_BODY))),
            FakeReply::Items => ProviderBody::InputItems(items_from(ITEMS_BODY)),
        };
        Ok(ProviderOutcome {
            body,
            model_id: String::from("fake-model-id"),
            api_base: String::from("http://fake.example/v1"),
            hidden: JsonMap::new(),
        })
    }
}

pub(super) fn polled_response(polling_id: &str, status: &str) -> PolledResponse {
    IndexMap::from([
        ("id".to_owned(), Json::Text(polling_id.to_owned())),
        ("object".to_owned(), Json::Text(String::from("response"))),
        ("status".to_owned(), Json::Text(status.to_owned())),
        ("output".to_owned(), Json::List(Vec::new())),
    ])
}

pub(super) fn owner(user_id: &str, team_id: &str) -> PollOwner {
    PollOwner {
        user_id: user_id.to_owned(),
        team_id: team_id.to_owned(),
        key_fingerprint: String::from("hashed-key"),
    }
}

pub(super) fn record_for(polling_id: &str, status: &str) -> StoredPollState {
    StoredPollState::Record(PollRecord {
        owner: Some(owner("user-a", "team_a")),
        response: polled_response(polling_id, status),
    })
}

pub(super) struct MemoryCache {
    entries: Mutex<BTreeMap<String, String>>,
    ops: Mutex<Vec<String>>,
    writes: Mutex<Vec<String>>,
    vanish_after_write: bool,
}

impl MemoryCache {
    pub(super) fn vanishing() -> Self {
        Self {
            entries: Mutex::new(BTreeMap::new()),
            ops: Mutex::new(Vec::new()),
            writes: Mutex::new(Vec::new()),
            vanish_after_write: true,
        }
    }

    pub(super) fn seed(&self, polling_id: &str, state: &StoredPollState) {
        let encoded = serde_json::to_string(state).expect("the poll state");
        self.entries
            .lock()
            .expect("the cache entries")
            .insert(get_cache_key(polling_id), encoded);
    }

    pub(super) fn stored(&self, polling_id: &str) -> Option<StoredPollState> {
        let text = {
            let entries = self.entries.lock().expect("the cache entries");
            entries.get(&get_cache_key(polling_id)).cloned()?
        };
        serde_json::from_str(&text).ok()
    }

    pub(super) fn last_write(&self) -> Option<StoredPollState> {
        let text = {
            let writes = self.writes.lock().expect("the write log");
            writes.last().cloned()?
        };
        serde_json::from_str(&text).ok()
    }

    pub(super) fn ops(&self) -> Vec<String> {
        self.ops.lock().expect("the cache log").clone()
    }

    fn log(&self, operation: &str, key: &str) {
        self.ops
            .lock()
            .expect("the cache log")
            .push(format!("{operation}:{key}"));
    }
}

impl Default for MemoryCache {
    fn default() -> Self {
        Self {
            entries: Mutex::new(BTreeMap::new()),
            ops: Mutex::new(Vec::new()),
            writes: Mutex::new(Vec::new()),
            vanish_after_write: false,
        }
    }
}

#[async_trait]
impl PollingCache for MemoryCache {
    async fn read(&self, key: &str) -> Result<Option<Vec<u8>>, PollingCacheError> {
        self.log("read", key);
        let written = !self.writes.lock().expect("the write log").is_empty();
        if self.vanish_after_write && written {
            return Ok(None);
        }
        let entries = self.entries.lock().expect("the cache entries");
        Ok(entries.get(key).map(|text| text.as_bytes().to_vec()))
    }

    async fn write(&self, key: &str, value: &str, _ttl: i64) -> Result<(), PollingCacheError> {
        self.log("write", key);
        self.writes
            .lock()
            .expect("the write log")
            .push(value.to_owned());
        self.entries
            .lock()
            .expect("the cache entries")
            .insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<i64, PollingCacheError> {
        self.log("delete", key);
        let removed = self
            .entries
            .lock()
            .expect("the cache entries")
            .remove(key)
            .is_some();
        Ok(i64::from(removed))
    }
}

pub(super) fn op_kinds(cache: &MemoryCache) -> Vec<String> {
    cache
        .ops()
        .iter()
        .map(|op| op.split(':').next().unwrap_or_default().to_owned())
        .collect()
}

pub(super) fn memory_store(cache: Arc<MemoryCache>) -> Arc<dyn PollingRouteStore> {
    let cache_trait: Arc<dyn PollingCache> = cache;
    polling_store(Some(cache_trait))
}

pub(super) fn no_cache_store() -> Arc<dyn PollingRouteStore> {
    polling_store(None)
}

fn polling_store(cache: Option<Arc<dyn PollingCache>>) -> Arc<dyn PollingRouteStore> {
    let store: Arc<dyn PollingRouteStore> = Arc::new(ResponsePollingStore {
        cache,
        ttl: DEFAULT_TTL,
        limits: ApiLimits::default(),
    });
    store
}

pub(super) fn polling_router(
    server: &Arc<ServerState>,
    polling: Arc<dyn PollingRouteStore>,
) -> (Router, Arc<FakeProcessor>) {
    let fake = FakeProcessor::new(FakeReply::Get);
    let processor: Arc<dyn ResponsesProcessor> = Arc::<FakeProcessor>::clone(&fake);
    let (state, _recorder) = read_state(server, ModelDefaults::default(), processor, polling);
    (router_for(state), fake)
}

pub(super) struct Answer {
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) body: Vec<u8>,
}

impl Answer {
    pub(super) fn json(&self) -> JsonValue {
        serde_json::from_slice(&self.body).unwrap_or(JsonValue::Null)
    }

    pub(super) fn header(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    }
}

pub(super) async fn send(router: &Router, request: Request<Body>) -> Answer {
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("the route answers");
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), 0x0010_0000_usize)
        .await
        .expect("the route body")
        .to_vec();
    Answer {
        status,
        headers,
        body,
    }
}

pub(super) fn provider_request(
    method: Method,
    path: &str,
    body: &str,
    caller: &AuthContext,
    call_id: &str,
) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .header("x-litellm-call-id", call_id)
        .body(Body::from(body.to_owned()))
        .expect("the route request");
    request.extensions_mut().insert(caller.clone());
    request
}

pub(super) fn bare_request(method: Method, path: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .expect("the bearerless request")
}

pub(super) fn rejected_request(method: Method, path: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer sk-not-admitted")
        .body(Body::empty())
        .expect("the rejected request")
}

pub(super) fn error_member(body: &JsonValue, name: &str) -> JsonValue {
    body.get("error")
        .and_then(|error| error.get(name))
        .cloned()
        .unwrap_or(JsonValue::Null)
}

pub(super) fn detail_text(answer: &Answer) -> String {
    answer
        .json()
        .get("detail")
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .to_owned()
}

pub(super) fn permission_error_is(body: &JsonValue) {
    assert_eq!(
        error_member(body, "type"),
        JsonValue::String(String::from("permission_error"))
    );
    assert_eq!(error_member(body, "param"), JsonValue::Null);
    assert_eq!(
        error_member(body, "code"),
        JsonValue::String(String::from("403"))
    );
}

pub(super) fn managed_response_id(
    server: &Arc<ServerState>,
    principal: &Principal,
    response_id: &str,
) -> String {
    let state = ResponsesReadState::from_server(server);
    let mut response = response_from(GET_BODY);
    response.id = response_id.to_owned();
    state
        .policy
        .encrypt(&mut response, principal)
        .expect("the managed id");
    response.id
}

pub(super) fn managed_id(server: &Arc<ServerState>, principal: &Principal) -> String {
    managed_response_id(server, principal, "resp_ok")
}

pub(super) struct ProviderCall {
    pub(super) method: String,
    pub(super) target: String,
    pub(super) headers: BTreeMap<String, String>,
    pub(super) body: String,
}

fn header_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index.saturating_add(4))
}

fn content_length(head: &[u8]) -> usize {
    let text = from_utf8(head)
        .expect("the provider request head is UTF-8")
        .to_ascii_lowercase();
    text.lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0)
}

async fn read_request(stream: &mut TcpStream) -> Vec<u8> {
    let mut received = Vec::new();
    let mut buffer = [0_u8; 4096];
    while let Ok(read) = stream.read(&mut buffer).await {
        if read == 0 {
            break;
        }
        received.extend_from_slice(&buffer[..read]);
        if let Some(end) = header_end(&received)
            && received.len() >= end.saturating_add(content_length(&received[..end]))
        {
            break;
        }
    }
    received
}

fn parse_provider_call(received: &[u8]) -> Option<ProviderCall> {
    let text = from_utf8(received).ok()?;
    let (head, body) = text.split_once("\r\n\r\n")?;
    let mut fields = head.split("\r\n").next()?.split_whitespace();
    let method = fields.next()?.to_owned();
    let target = fields.next()?.to_owned();
    let headers = head
        .split("\r\n")
        .skip(1)
        .filter_map(|line| {
            line.split_once(':')
                .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect();
    Some(ProviderCall {
        method,
        target,
        headers,
        body: body.to_owned(),
    })
}

pub(super) fn query_params(target: &str) -> (String, BTreeMap<String, String>) {
    let (path, query) = target
        .split_once('?')
        .map_or((target, ""), |(path, query)| (path, query));
    let params = form_urlencoded::parse(query.as_bytes())
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    (path.to_owned(), params)
}

async fn answer_provider_after(
    listener: &TcpListener,
    status: u16,
    reply: &str,
    delay: Duration,
) -> Option<ProviderCall> {
    let Ok(Ok((mut stream, _peer))) = timeout(Duration::from_secs(2), listener.accept()).await
    else {
        return None;
    };
    let received = read_request(&mut stream).await;
    sleep(delay).await;
    let head = format!(
        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\ncontent-type: application/json\r\nx-ratelimit-remaining-requests: 7\r\nconnection: close\r\n\r\n",
        reply.len()
    );
    let _write_result = stream.write_all(format!("{head}{reply}").as_bytes()).await;
    parse_provider_call(&received)
}

pub(super) struct ProviderResponse<'response> {
    pub(super) status: u16,
    pub(super) body: &'response str,
    pub(super) delay: Duration,
}

pub(super) async fn timed_provider_exchange(
    router: &Router,
    request: Request<Body>,
    listener: &TcpListener,
    response: ProviderResponse<'_>,
) -> (Answer, ProviderCall, Duration) {
    let (answer_and_time, call) = tokio::join!(
        async {
            let started = Instant::now();
            let answer = send(router, request).await;
            (answer, started.elapsed())
        },
        answer_provider_after(listener, response.status, response.body, response.delay)
    );
    let (answer, elapsed) = answer_and_time;
    let provider_call = call.expect("the provider received the request");
    (answer, provider_call, elapsed)
}

pub(super) async fn exchange(
    router: &Router,
    request: Request<Body>,
    listener: &TcpListener,
    status: u16,
    reply: &str,
) -> (Answer, ProviderCall) {
    let response = ProviderResponse {
        status,
        body: reply,
        delay: Duration::ZERO,
    };
    let (answer, call, _elapsed) =
        timed_provider_exchange(router, request, listener, response).await;
    (answer, call)
}

pub(super) async fn live_rig() -> (TcpListener, Arc<ServerState>, Router, Arc<RecordingPreCall>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the provider listener");
    let address = listener.local_addr().expect("the provider address");
    let base = format!("http://{address}/v1");
    let server = routed_state(&live_config(&base));
    let processor: Arc<dyn ResponsesProcessor> = Arc::new(ServerProcessor {
        state: Arc::clone(&server),
    });
    let (state, recorder) = read_state(&server, completion_default(), processor, no_cache_store());
    (listener, server, router_for(state), recorder)
}
