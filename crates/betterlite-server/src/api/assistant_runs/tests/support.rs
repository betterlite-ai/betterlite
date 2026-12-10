use std::collections::BTreeMap;
use std::mem;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, BodyDataStream, to_bytes};
use axum::extract::Extension;
use axum::http::{Method, Request, Response};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::thread_runs::records::{RunEvent, RunReply};
use futures_util::StreamExt as _;
use futures_util::stream;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::sync::Notify;
use tokio::time::sleep;
use tower::ServiceExt as _;

use crate::api::assistant_dispatch::error::AssistantDispatchError;
use crate::auth::auth_identity::AuthContext;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

use super::super::dispatch::{RunDispatch, RunDispatched, RunEntry};
use super::super::errors::ExceptionView;
use super::super::generator::{GeneratorSteps, PlainSteps};
use super::super::handler::routes_with;
use super::super::hooks::{
    HttpExceptionView, RunEventSource, RunHookError, RunHooks, RunStreamFailure,
};
use super::super::state::RunRouteState;

// JSON for the tests through serde_json's parser, so no banned object path and no inferred literal type reaches the lint table
macro_rules! json {
    ($($part:tt)*) => {
        serde_json::from_str::<JsonValue>(stringify!($($part)*)).expect("the test JSON")
    };
}
pub(crate) use json;

pub(crate) const MODEL_LIST: &str = "model_list:\n  - {model_name: g, litellm_params: {model: openai/up, api_base: 'http://127.0.0.1:9/v1', api_key: deployment-key, timeout: 30}}\n";
pub(crate) const KEY_FIELDS: &str =
    r#"{"api_key":"sk-run","allowed_model_region":"eu","spend":0.1}"#;

pub(crate) fn server_with(extra: &str) -> Arc<ServerState> {
    let document = format!("{MODEL_LIST}{extra}");
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&document)
    .expect("the config loads");
    server(&config)
}

pub(crate) fn keepalive_server(interval: &str) -> Arc<ServerState> {
    server_with(&format!(
        "litellm_settings:\n  sse_keepalive_ping_interval_seconds: {interval}\n"
    ))
}

pub(crate) fn server_without_models() -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("model_list: []\n")
    .expect("the config loads");
    server(&config)
}

fn server(config: &Config) -> Arc<ServerState> {
    let executor =
        chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(3)).expect("the executor");
    let shared_state = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .expect("the shared state");
    Arc::new(ServerState::new(
        config,
        Arc::new(executor),
        Arc::new(shared_state),
    ))
}

// Concrete fixtures coerce here; Arc::clone at the call sites cannot infer a trait object
pub(crate) fn run_state<D, H, S>(
    dispatch: Option<Arc<D>>,
    hooks: Arc<H>,
    steps: Arc<S>,
) -> Arc<RunRouteState>
where
    D: RunDispatch + 'static,
    H: RunHooks + 'static,
    S: GeneratorSteps + 'static,
{
    Arc::new(RunRouteState {
        dispatch: dispatch.map(|entry| -> Arc<dyn RunDispatch> { entry }),
        hooks,
        steps,
    })
}

pub(crate) fn post(uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .expect("the request builds")
}

pub(crate) fn post_with_key(uri: &str, body: &str, fields: &str) -> Request<Body> {
    let (mut parts, payload) = post(uri, body).into_parts();
    parts.extensions.insert(auth_for(key(fields)));
    Request::from_parts(parts, payload)
}

pub(crate) fn key(fields: &str) -> UserAPIKeyAuth {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).expect("key fields");
    UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).expect("a key record")
}

fn auth_for(record: UserAPIKeyAuth) -> AuthContext {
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
            source_key: SourceKey(Some(record)),
        },
    }
}

pub(crate) fn app(server: Arc<ServerState>, run: Arc<RunRouteState>) -> Router {
    Router::new()
        .merge(routes_with(run))
        .layer(Extension(server))
}

pub(crate) async fn send(
    server: Arc<ServerState>,
    run: Arc<RunRouteState>,
    request: Request<Body>,
) -> Response<Body> {
    app(server, run)
        .oneshot(request)
        .await
        .expect("the route answers")
}

pub(crate) async fn body_text(response: Response<Body>) -> String {
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("the response body");
    String::from_utf8(bytes.to_vec()).expect("a utf-8 body")
}

pub(crate) async fn body_json(response: Response<Body>) -> JsonValue {
    serde_json::from_str(&body_text(response).await).expect("a JSON body")
}

pub(crate) type Frames = Pin<Box<BodyDataStream>>;

pub(crate) fn frames(response: Response<Body>) -> Frames {
    Box::pin(response.into_body().into_data_stream())
}

pub(crate) async fn next_frame(reader: &mut Frames) -> Option<String> {
    let chunk = reader.next().await?;
    let bytes = chunk.expect("a frame chunk");
    Some(String::from_utf8(bytes.to_vec()).expect("a utf-8 frame"))
}

pub(crate) async fn read_frames(response: Response<Body>) -> Vec<String> {
    let mut reader = frames(response);
    let mut read = Vec::new();
    while let Some(frame) = next_frame(&mut reader).await {
        read.push(frame);
    }
    read
}

pub(crate) fn frame_json(frame: &str) -> JsonValue {
    let payload = frame
        .strip_prefix("data: ")
        .expect("a data frame")
        .strip_suffix("\n\n")
        .expect("a blank line after the frame");
    serde_json::from_str(payload).expect("a JSON frame")
}

pub(crate) fn run_reply(id: &str, status: &str) -> RunReply {
    RunReply {
        id: id.to_owned(),
        assistant_id: String::from("asst_a"),
        cancelled_at: None,
        completed_at: Some(2),
        created_at: 1,
        expires_at: None,
        failed_at: None,
        incomplete_details: None,
        instructions: String::from("be brief"),
        last_error: None,
        max_completion_tokens: None,
        max_prompt_tokens: None,
        metadata: None,
        model: String::from("gpt-4o-mini"),
        object: String::from("thread.run"),
        parallel_tool_calls: true,
        required_action: None,
        response_format: None,
        started_at: Some(1),
        status: status.to_owned(),
        thread_id: String::from("thread_a"),
        tool_choice: None,
        tools: Vec::new(),
        truncation_strategy: None,
        usage: None,
        temperature: None,
        top_p: None,
        extra: BTreeMap::new(),
    }
}

pub(crate) fn named(event: &str, data: JsonValue) -> RunEvent {
    RunEvent::Named {
        event: event.to_owned(),
        data,
        extra: BTreeMap::new(),
    }
}

pub(crate) fn events(items: Vec<Result<RunEvent, RunStreamFailure>>) -> RunEventSource {
    stream::iter(items).boxed()
}

pub(crate) fn ok_events(items: Vec<RunEvent>) -> RunEventSource {
    stream::iter(items.into_iter().map(Ok)).boxed()
}

pub(crate) fn delayed_events(event: RunEvent, delay: Duration) -> RunEventSource {
    stream::once(async move {
        sleep(delay).await;
        Ok(event)
    })
    .boxed()
}

// A stream that yields one event only once the test signals, so a keepalive always precedes the event.
pub(crate) fn gated_events(event: RunEvent, gate: &Arc<Notify>) -> RunEventSource {
    let signal = Arc::clone(gate);
    stream::once(async move {
        signal.notified().await;
        Ok(event)
    })
    .boxed()
}

// A stream that panics if anything polls it, for the "hook replaces before the first poll" test.
pub(crate) fn panicking_events(message: &str) -> RunEventSource {
    let text = message.to_owned();
    stream::poll_fn(
        move |_cx| -> Poll<Option<Result<RunEvent, RunStreamFailure>>> { panic!("{text}") },
    )
    .boxed()
}

// The entered-iterator futures the streaming tests hand to a fake dispatch.
pub(crate) fn preopened(events: RunEventSource) -> RunEntry {
    RunEntry {
        enter: Box::pin(async move { Ok(events) }),
    }
}

pub(crate) fn failing(failure: RunStreamFailure) -> RunEntry {
    RunEntry {
        enter: Box::pin(async move { Err(failure) }),
    }
}

// A stream that never yields, holding a flag that flips when the iterator is dropped.
pub(crate) fn guarded_pending(flag: &Arc<AtomicBool>) -> RunEventSource {
    let guard = DropFlag(Arc::clone(flag));
    stream::poll_fn(
        move |_cx| -> Poll<Option<Result<RunEvent, RunStreamFailure>>> {
            let _held = &guard;
            Poll::Pending
        },
    )
    .boxed()
}

// A stream that yields one event, then stays pending while holding the flag.
pub(crate) fn guarded_after(event: RunEvent, flag: &Arc<AtomicBool>) -> RunEventSource {
    let pending = guarded_pending(flag);
    stream::iter(vec![Ok::<RunEvent, RunStreamFailure>(event)])
        .chain(pending)
        .boxed()
}

pub(crate) struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

enum Script {
    Polled(Box<RunReply>),
    Streaming(Option<RunEntry>),
    Error(String),
    ErrorOnSignal(String, Arc<Notify>),
    Dispatch(Option<Box<AssistantDispatchError>>),
}

struct DispatchState {
    script: Script,
    calls: Vec<DispatchCall>,
}

#[derive(Clone)]
pub(crate) struct DispatchCall {
    pub(crate) thread_id: String,
    pub(crate) data: BTreeMap<String, Json>,
}

pub(crate) struct FakeDispatch(Arc<Mutex<DispatchState>>);

impl FakeDispatch {
    fn new(script: Script) -> Self {
        Self(Arc::new(Mutex::new(DispatchState {
            script,
            calls: Vec::new(),
        })))
    }

    pub(crate) fn polled(reply: RunReply) -> Self {
        Self::new(Script::Polled(Box::new(reply)))
    }

    pub(crate) fn streaming(entry: RunEntry) -> Self {
        Self::new(Script::Streaming(Some(entry)))
    }

    pub(crate) fn failing(message: &str) -> Self {
        Self::new(Script::Error(message.to_owned()))
    }

    // A dispatch that fails only once the test signals, so a keepalive always precedes the answer.
    pub(crate) fn failing_on_signal(message: &str, gate: &Arc<Notify>) -> Self {
        Self::new(Script::ErrorOnSignal(message.to_owned(), Arc::clone(gate)))
    }

    pub(crate) fn error(error: AssistantDispatchError) -> Self {
        Self::new(Script::Dispatch(Some(Box::new(error))))
    }

    pub(crate) fn calls(&self) -> Vec<DispatchCall> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .calls
            .clone()
    }
}

#[async_trait]
impl RunDispatch for FakeDispatch {
    async fn dispatch(
        &self,
        thread_id: &str,
        data: &BTreeMap<String, Json>,
    ) -> Result<RunDispatched, AssistantDispatchError> {
        let gated = {
            let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            state.calls.push(DispatchCall {
                thread_id: thread_id.to_owned(),
                data: data.clone(),
            });
            match &state.script {
                Script::ErrorOnSignal(message, gate) => Some((message.clone(), Arc::clone(gate))),
                Script::Polled(_)
                | Script::Streaming(_)
                | Script::Error(_)
                | Script::Dispatch(_) => None,
            }
        };
        if let Some((message, gate)) = gated {
            gate.notified().await;
            return Err(AssistantDispatchError::Exception { message });
        }
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        respond(&mut state.script)
    }
}

fn respond(script: &mut Script) -> Result<RunDispatched, AssistantDispatchError> {
    match script {
        Script::Polled(reply) => Ok(RunDispatched::Polled(Box::new(Some(
            reply.as_ref().clone(),
        )))),
        Script::Streaming(entry) => entry.take().map_or_else(
            || Err(called_twice()),
            |started| Ok(RunDispatched::Streaming(started)),
        ),
        Script::Error(message) => Err(AssistantDispatchError::Exception {
            message: message.clone(),
        }),
        Script::ErrorOnSignal(message, _gate) => Err(AssistantDispatchError::Exception {
            message: message.clone(),
        }),
        Script::Dispatch(error) => error
            .take()
            .map_or_else(|| Err(called_twice()), |failure| Err(*failure)),
    }
}

fn called_twice() -> AssistantDispatchError {
    AssistantDispatchError::Exception {
        message: String::from("the dispatcher was called twice"),
    }
}

pub(crate) enum StreamingMode {
    PassThrough,
    Replace(RunEventSource),
    Http(HttpExceptionView),
    Broken(String),
}

pub(crate) enum FailureMode {
    Ignore,
    Replace(HttpExceptionView),
    Http(HttpExceptionView),
    Broken(String),
}

struct HooksState {
    streaming_calls: usize,
    streaming_data: Vec<JsonMap>,
    failure_calls: Vec<FailureCall>,
    success_calls: Vec<String>,
    streaming_mode: StreamingMode,
    failure_mode: FailureMode,
}

#[derive(Clone)]
pub(crate) struct FailureCall {
    pub(crate) view: ExceptionView,
    pub(crate) data: JsonMap,
}

pub(crate) struct FakeHooks(Mutex<HooksState>);

impl FakeHooks {
    pub(crate) fn new() -> Self {
        Self(Mutex::new(HooksState {
            streaming_calls: 0,
            streaming_data: Vec::new(),
            failure_calls: Vec::new(),
            success_calls: Vec::new(),
            streaming_mode: StreamingMode::PassThrough,
            failure_mode: FailureMode::Ignore,
        }))
    }

    pub(crate) fn with_streaming(mode: StreamingMode) -> Self {
        let hooks = Self::new();
        hooks.set_streaming(mode);
        hooks
    }

    pub(crate) fn with_failure(mode: FailureMode) -> Self {
        let hooks = Self::new();
        hooks.set_failure(mode);
        hooks
    }

    fn set_streaming(&self, mode: StreamingMode) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .streaming_mode = mode;
    }

    fn set_failure(&self, mode: FailureMode) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .failure_mode = mode;
    }

    pub(crate) fn streaming_calls(&self) -> usize {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .streaming_calls
    }

    pub(crate) fn streaming_data(&self) -> Vec<JsonMap> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .streaming_data
            .clone()
    }

    pub(crate) fn failure_calls(&self) -> Vec<FailureCall> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .failure_calls
            .clone()
    }

    pub(crate) fn success_calls(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .success_calls
            .clone()
    }
}

#[async_trait]
impl RunHooks for FakeHooks {
    async fn streaming(
        &self,
        _key: Option<&UserAPIKeyAuth>,
        events: RunEventSource,
        data: &JsonMap,
    ) -> Result<RunEventSource, RunHookError> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.streaming_calls = state.streaming_calls.saturating_add(1);
        state.streaming_data.push(data.clone());
        let mode = mem::replace(&mut state.streaming_mode, StreamingMode::PassThrough);
        drop(state);
        match mode {
            StreamingMode::PassThrough => Ok(events),
            StreamingMode::Replace(replacement) => Ok(replacement),
            StreamingMode::Http(http) => Err(RunHookError::Http(http)),
            StreamingMode::Broken(message) => Err(RunHookError::Broken(message)),
        }
    }

    async fn failure(
        &self,
        _key: Option<&UserAPIKeyAuth>,
        failure: &ExceptionView,
        data: &JsonMap,
    ) -> Result<Option<HttpExceptionView>, RunHookError> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.failure_calls.push(FailureCall {
            view: failure.clone(),
            data: data.clone(),
        });
        let mode = mem::replace(&mut state.failure_mode, FailureMode::Ignore);
        drop(state);
        match mode {
            FailureMode::Ignore => Ok(None),
            FailureMode::Replace(http) => Ok(Some(http)),
            FailureMode::Http(http) => Err(RunHookError::Http(http)),
            FailureMode::Broken(message) => Err(RunHookError::Broken(message)),
        }
    }

    fn success_status(&self, call_id: &str) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .success_calls
            .push(call_id.to_owned());
    }
}

struct StepsState {
    serialize_calls: usize,
    write_calls: usize,
    fail_serialize_at: Option<usize>,
    fail_write_at: Option<usize>,
}

pub(crate) struct FakeSteps(Mutex<StepsState>);

impl FakeSteps {
    pub(crate) fn failing_serialize_at(index: usize) -> Self {
        Self::failing(Some(index), None)
    }

    pub(crate) fn failing_write_at(index: usize) -> Self {
        Self::failing(None, Some(index))
    }

    fn failing(fail_serialize_at: Option<usize>, fail_write_at: Option<usize>) -> Self {
        Self(Mutex::new(StepsState {
            serialize_calls: 0,
            write_calls: 0,
            fail_serialize_at,
            fail_write_at,
        }))
    }
}

impl GeneratorSteps for FakeSteps {
    fn event_text(&self, event: &RunEvent) -> Result<String, ExceptionView> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.serialize_calls = state.serialize_calls.saturating_add(1);
        if Some(state.serialize_calls) == state.fail_serialize_at {
            return Err(ExceptionView::plain(String::from(
                "cannot serialize the event",
            )));
        }
        drop(state);
        PlainSteps.event_text(event)
    }

    fn write(&self, _frame: &str) -> Option<String> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.write_calls = state.write_calls.saturating_add(1);
        let failed = Some(state.write_calls) == state.fail_write_at;
        drop(state);
        failed.then(|| String::from("the client went away"))
    }
}
