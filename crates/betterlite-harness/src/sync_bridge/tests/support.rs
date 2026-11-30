use std::collections::{BTreeMap, VecDeque};
use std::future::{self, Future};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use async_stream::stream;
use futures_core::Stream;
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio::io::{Empty, Sink, empty};
use tokio::sync::{Barrier, Notify, SetOnce};
use tokio::time::timeout;

use crate::agent_api::args::{ResumeArgs, RunArgs, SessionArgs, StateInput};
use crate::context::{EndpointAccess, SessionContext, SessionSettings};
use crate::errors::HarnessError;
use crate::events::{Approval, Decision, Event, RunResult};
use crate::handlers::BaseHarnessHandler;
use crate::options::DeepAgentsOptions;
use crate::sandbox::{CompletedRun, Process, Sandbox, SandboxCommand};
use crate::session::SessionParameters;
use crate::session::routing::ProxySettings;
use crate::session_runtime::endpoint::{
    EndpointRequest, RunningEndpoint, SessionEndpoints, UsageCounters,
};
use crate::session_runtime::error::SessionRuntimeError;
use crate::session_runtime::registry::harness_capabilities;
use crate::state::{STATE_VERSION, State};
use crate::sync_bridge::error::SyncBridgeError;
use crate::sync_bridge::runtime::SyncRuntime;
use crate::sync_bridge::session::SyncSession;
use crate::sync_bridge::stream::SyncEventStream;
use crate::transformation::BaseHarnessConfig;
use crate::types::{Capabilities, Harness, JsonObject, PermissionMode, Usage};

type Started = Result<(), HarnessError>;

pub(crate) const WAIT: Duration = Duration::from_secs(10);

pub(crate) type TestSession = SyncSession<TestSandbox, ScriptedHandler, NoEndpoints>;
pub(crate) type TestSessionArgs = SessionArgs<TestSandbox, ScriptedHandler, NoEndpoints>;
pub(crate) type TestRunArgs = RunArgs<TestSandbox, ScriptedHandler, NoEndpoints>;
pub(crate) type TestResumeArgs = ResumeArgs<TestSandbox, ScriptedHandler, NoEndpoints>;

pub(crate) struct TestConfig;

impl BaseHarnessConfig for TestConfig {
    type Options = DeepAgentsOptions;
    const HARNESS: Harness = Harness::DeepAgents;
    const USES_MODEL_ENDPOINT: bool = false;

    fn capabilities(&self) -> Capabilities {
        harness_capabilities(Harness::DeepAgents)
    }
}

#[derive(Clone, Default)]
pub(crate) struct Recording {
    calls: Arc<Mutex<Vec<String>>>,
    changed: Arc<Condvar>,
    native: Arc<Mutex<Option<String>>>,
    history: Arc<Mutex<Vec<JsonObject>>>,
    stop_gate: Arc<Mutex<Option<Arc<Notify>>>>,
}

impl Recording {
    pub(crate) fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    pub(crate) fn saw(&self, call: &str) -> bool {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .any(|recorded| recorded.as_str() == call)
    }

    pub(crate) fn count(&self, prefix: &str) -> usize {
        let calls = self.calls.lock().unwrap();
        count_with_prefix(&calls, prefix)
    }

    pub(crate) fn set_native(&self, native_session_id: Option<&str>) {
        *self.native.lock().unwrap() = native_session_id.map(str::to_owned);
    }

    pub(crate) fn set_history(&self, messages: Vec<JsonObject>) {
        *self.history.lock().unwrap() = messages;
    }

    // stop records itself and then waits for the returned gate, so a test can watch what the caller does meanwhile
    pub(crate) fn hold_stop(&self) -> Arc<Notify> {
        let gate = Arc::new(Notify::new());
        *self.stop_gate.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    pub(crate) fn handler(&self, plan: &Plan) -> ScriptedHandler {
        ScriptedHandler {
            config: TestConfig,
            plan: plan.clone(),
            recording: self.clone(),
        }
    }

    fn record(&self, call: String) {
        self.calls.lock().unwrap().push(call);
        self.changed.notify_all();
    }

    pub(crate) fn wait_for(&self, wanted: &str) {
        let mut calls = self.calls.lock().unwrap();
        let deadline = Instant::now()
            .checked_add(WAIT)
            .unwrap_or_else(Instant::now);
        while !calls.iter().any(|call| call.as_str() == wanted) {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                panic!("timed out waiting for {wanted}: {calls:?}");
            };
            let (guard, _timed_out) = self.changed.wait_timeout(calls, remaining).unwrap();
            calls = guard;
        }
        // significant_drop_tightening cannot see that the loop needs the guard
        drop(calls);
    }

    // asserts that no more calls with this prefix arrive for the whole window
    pub(crate) fn stays_at_most(&self, prefix: &str, limit: usize, window: Duration) {
        let mut calls = self.calls.lock().unwrap();
        let deadline = Instant::now()
            .checked_add(window)
            .unwrap_or_else(Instant::now);
        loop {
            assert!(
                count_with_prefix(&calls, prefix) <= limit,
                "more than {limit} {prefix} calls: {calls:?}"
            );
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return;
            };
            let (guard, _timed_out) = self.changed.wait_timeout(calls, remaining).unwrap();
            calls = guard;
        }
    }
}

fn count_with_prefix(calls: &[String], prefix: &str) -> usize {
    calls.iter().filter(|call| call.starts_with(prefix)).count()
}

#[derive(Clone, Default)]
pub(crate) struct Plan {
    items: Arc<Mutex<VecDeque<Vec<Event>>>>,
    pending: Arc<AtomicBool>,
    outcomes: Arc<Mutex<VecDeque<Outcome>>>,
}

impl Plan {
    pub(crate) fn push_event(&self, event: Event) {
        self.items.lock().unwrap().push_back(vec![event]);
    }

    // one batch per turn, since a session can run several turns
    pub(crate) fn push_turn(&self, events: Vec<Event>) {
        self.items.lock().unwrap().push_back(events);
    }

    pub(crate) fn push_outcome(&self, outcome: Outcome) {
        self.outcomes.lock().unwrap().push_back(outcome);
    }

    pub(crate) fn set_pending(&self) {
        self.pending.store(true, Ordering::SeqCst);
    }

    fn take_items(&self) -> Vec<Event> {
        self.items.lock().unwrap().pop_front().unwrap_or_default()
    }

    fn take_pending(&self) -> bool {
        self.pending.swap(false, Ordering::SeqCst)
    }

    fn take_outcome(&self) -> Option<Outcome> {
        self.outcomes.lock().unwrap().pop_front()
    }

    fn apply_outcome<S>(&self, context: &mut SessionContext<S>) {
        let Some(outcome) = self.take_outcome() else {
            return;
        };
        if let Some(text) = outcome.final_text {
            context.outcome.final_text = text;
        }
        if let Some(output_json) = outcome.output_json {
            context.outcome.output_json = Some(output_json);
        }
        if let Some(usage) = outcome.usage {
            context.outcome.usage = usage;
        }
        if let Some(cost) = outcome.cost {
            context.outcome.cost = cost;
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Outcome {
    pub(crate) final_text: Option<String>,
    pub(crate) output_json: Option<String>,
    // cumulative counters, as a harness reports them after each turn
    pub(crate) usage: Option<Usage>,
    pub(crate) cost: Option<Decimal>,
}

pub(crate) struct ScriptedHandler {
    config: TestConfig,
    plan: Plan,
    recording: Recording,
}

struct TurnGuard {
    recording: Recording,
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        self.recording.record("turn-dropped".to_owned());
    }
}

impl BaseHarnessHandler for ScriptedHandler {
    type Config = TestConfig;

    fn config(&self) -> &TestConfig {
        &self.config
    }

    fn start<S>(&mut self, _context: &mut SessionContext<S>) -> impl Future<Output = Started> {
        self.recording.record("start".to_owned());
        future::ready(Ok(()))
    }

    fn turn<S>(
        &mut self,
        context: &mut SessionContext<S>,
        _prompt: &str,
    ) -> impl Stream<Item = Result<Event, HarnessError>> + Send {
        self.recording.record("turn".to_owned());
        self.plan.apply_outcome(context);
        let plan = self.plan.clone();
        let recording = self.recording.clone();
        stream! {
            let _guard = TurnGuard { recording: recording.clone() };
            let pending = plan.take_pending();
            for event in plan.take_items() {
                let answer = match &event {
                    Event::Approval(approval) => Some(Arc::clone(&approval.decision)),
                    Event::Text { .. }
                    | Event::Reasoning { .. }
                    | Event::ToolCall { .. }
                    | Event::ToolResult { .. }
                    | Event::FileChange(_)
                    | Event::Compaction { .. }
                    | Event::Done { .. } => None,
                };
                recording.record(format!("yield:{}", event_label(&event)));
                yield Ok(event);
                if let Some(decision) = answer {
                    recording.record(format!("approval-seen:{:?}", decision.get()));
                }
            }
            if pending {
                future::pending::<()>().await;
            }
        }
    }

    fn stop<S>(&mut self, _context: &mut SessionContext<S>) -> impl Future<Output = Started> {
        self.recording.record("stop".to_owned());
        let gate = self.recording.stop_gate.lock().unwrap().clone();
        async move {
            if let Some(signal) = gate {
                signal.notified().await;
            }
            Ok(())
        }
    }

    fn native_session_id(&self) -> Option<String> {
        self.recording.native.lock().unwrap().clone()
    }

    fn resume<S>(
        &mut self,
        _context: &mut SessionContext<S>,
        native_session_id: &str,
    ) -> impl Future<Output = Started> {
        self.recording.record(format!("resume:{native_session_id}"));
        future::ready(Ok(()))
    }

    fn history<S>(
        &self,
        _context: &SessionContext<S>,
    ) -> impl Future<Output = Result<Vec<JsonObject>, HarnessError>> + Send
    where
        S: Sync,
    {
        let messages = self.recording.history.lock().unwrap().clone();
        future::ready(Ok(messages))
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct TestSandbox;

impl Sandbox for TestSandbox {
    type Process = NoProcess;

    fn workdir(&self) -> &'static str {
        "/work"
    }

    fn exec(
        &self,
        _command: &SandboxCommand,
    ) -> impl Future<Output = Result<NoProcess, HarnessError>> + Send {
        let process = NoProcess {
            stdout: empty(),
            stderr: empty(),
        };
        future::ready(Ok(process))
    }

    fn run(
        &self,
        _command: &SandboxCommand,
        _timeout: Duration,
        _max_output_bytes: usize,
    ) -> impl Future<Output = Result<CompletedRun, HarnessError>> + Send {
        future::ready(Err(HarnessError::SessionClosed))
    }

    fn read(
        &self,
        _path: &str,
        _max_bytes: usize,
    ) -> impl Future<Output = Result<Vec<u8>, HarnessError>> + Send {
        future::ready(Err(HarnessError::SessionClosed))
    }

    fn write(
        &self,
        _path: &str,
        _data: &[u8],
    ) -> impl Future<Output = Result<(), HarnessError>> + Send {
        future::ready(Err(HarnessError::SessionClosed))
    }

    fn host_url(&self, port: u16) -> String {
        format!("http://127.0.0.1:{port}")
    }

    fn which(
        &self,
        _binary: &str,
    ) -> impl Future<Output = Result<Option<String>, HarnessError>> + Send {
        future::ready(Ok(None))
    }

    fn snapshot(
        &self,
    ) -> impl Future<Output = Result<BTreeMap<String, String>, HarnessError>> + Send {
        future::ready(Ok(BTreeMap::new()))
    }

    fn tempdir(&self) -> impl Future<Output = Result<String, HarnessError>> + Send {
        future::ready(Err(HarnessError::SessionClosed))
    }

    fn close(&self) -> impl Future<Output = Result<(), HarnessError>> + Send {
        future::ready(Ok(()))
    }
}

pub(crate) struct NoProcess {
    stdout: Empty,
    stderr: Empty,
}

impl Process for NoProcess {
    type Stdin = Sink;
    type Stdout = Empty;
    type Stderr = Empty;

    fn stdin(&mut self) -> Option<&mut Sink> {
        None
    }

    fn close_stdin(&mut self) {}

    fn stdout(&mut self) -> &mut Empty {
        &mut self.stdout
    }

    fn stderr(&mut self) -> &mut Empty {
        &mut self.stderr
    }

    fn wait(&mut self) -> impl Future<Output = Result<i32, HarnessError>> + Send {
        future::ready(Ok(0_i32))
    }

    fn kill(&mut self) -> impl Future<Output = Result<(), HarnessError>> + Send {
        future::ready(Ok(()))
    }
}

#[derive(Clone, Default)]
pub(crate) struct EndpointLog {
    opens: Arc<AtomicUsize>,
}

impl EndpointLog {
    pub(crate) fn opens(&self) -> usize {
        self.opens.load(Ordering::SeqCst)
    }

    fn endpoints(&self) -> NoEndpoints {
        NoEndpoints { log: self.clone() }
    }
}

pub(crate) struct NoEndpoints {
    log: EndpointLog,
}

impl SessionEndpoints for NoEndpoints {
    type Running = NoRunning;

    fn open(
        &self,
        _request: EndpointRequest,
    ) -> impl Future<Output = Result<NoRunning, SessionRuntimeError>> + Send {
        self.log.opens.fetch_add(1, Ordering::SeqCst);
        future::ready(Ok(NoRunning))
    }
}

pub(crate) struct NoRunning;

impl RunningEndpoint for NoRunning {
    fn access(&self) -> EndpointAccess {
        EndpointAccess {
            url: "http://127.0.0.1:41234".to_owned(),
            port: 41_234,
            token: SecretString::from("sk-scripted".to_owned()),
            model: None,
        }
    }

    fn usage_counters(&self) -> UsageCounters {
        UsageCounters::default()
    }

    fn stop(&mut self) -> impl Future<Output = Result<(), SessionRuntimeError>> + Send {
        future::ready(Ok(()))
    }
}

#[derive(Clone, Default)]
pub(crate) struct Fixture {
    pub(crate) plan: Plan,
    pub(crate) recording: Recording,
    pub(crate) endpoints: EndpointLog,
}

impl Fixture {
    pub(crate) fn session(&self, settings: SessionSettings) -> TestSessionArgs {
        let directory = PathBuf::from(TestSandbox.workdir());
        let parameters = SessionParameters {
            settings,
            install: false,
        };
        SessionArgs {
            harness: Harness::DeepAgents,
            sandbox: TestSandbox,
            parameters,
            proxy: ProxySettings::default(),
            directory,
            handler: self.recording.handler(&self.plan),
            endpoints: self.endpoints.endpoints(),
        }
    }

    pub(crate) fn run(&self, prompt: &str, settings: SessionSettings) -> TestRunArgs {
        RunArgs {
            prompt: prompt.to_owned(),
            session: self.session(settings),
        }
    }

    pub(crate) fn resume(&self, state: StateInput, settings: SessionSettings) -> TestResumeArgs {
        let session = self.session(settings);
        ResumeArgs {
            state,
            sandbox: session.sandbox,
            parameters: session.parameters,
            proxy: session.proxy,
            directory: session.directory,
            handler: session.handler,
            endpoints: session.endpoints,
        }
    }
}

pub(crate) fn settings() -> SessionSettings {
    SessionSettings {
        model: Some("gpt-4o".to_owned()),
        gateway: None,
        api_key: None,
        api_base: None,
        instructions: None,
        skills: Vec::new(),
        disable_tools: Vec::new(),
        permissions: PermissionMode::Full,
        on_approval: None,
        output_schema: None,
        max_turns: None,
        timeout: None,
        metadata: JsonObject::new(),
        options: None,
    }
}

pub(crate) fn harness_state(
    harness: Harness,
    native_session_id: Option<&str>,
    model: Option<&str>,
) -> State {
    State {
        harness,
        native_session_id: native_session_id.map(str::to_owned),
        workdir: "/work".to_owned(),
        model: model.map(str::to_owned),
        version: STATE_VERSION,
    }
}

pub(crate) fn text(delta: &str) -> Event {
    Event::Text {
        delta: delta.to_owned(),
    }
}

pub(crate) fn approval_event(tool: &str) -> (Event, Arc<SetOnce<Decision>>) {
    let decision = Arc::new(SetOnce::new());
    let event = Event::Approval(Approval {
        tool: tool.to_owned(),
        input: JsonObject::new(),
        decision: Arc::clone(&decision),
    });
    (event, decision)
}

pub(crate) fn sync_runtime() -> Arc<SyncRuntime> {
    Arc::new(SyncRuntime::new().unwrap())
}

pub(crate) async fn race_barrier(barrier: Arc<Barrier>) -> Option<(ThreadId, String)> {
    if timeout(WAIT, barrier.wait()).await.is_err() {
        return None;
    }
    let running = thread::current();
    let name = running.name().map(str::to_owned)?;
    Some((running.id(), name))
}

pub(crate) fn error_of<T>(result: Result<T, SyncBridgeError>) -> SyncBridgeError {
    match result {
        Ok(_value) => panic!("the call succeeded"),
        Err(error) => error,
    }
}

pub(crate) fn run_until_ready(session: &TestSession) -> RunResult {
    let deadline = Instant::now()
        .checked_add(WAIT)
        .unwrap_or_else(Instant::now);
    loop {
        match session.run("ready".to_owned()) {
            Ok(result) => return result,
            Err(SyncBridgeError::TurnRunning) if Instant::now() < deadline => {
                thread::park_timeout(Duration::from_millis(2));
            }
            Err(error) => panic!("the session never became free: {error}"),
        }
    }
}

pub(crate) fn drain(stream: &mut SyncEventStream) -> Vec<Result<Event, SyncBridgeError>> {
    stream.by_ref().collect()
}

pub(crate) fn labels(items: &[Result<Event, SyncBridgeError>]) -> Vec<String> {
    items.iter().map(item_label).collect()
}

fn item_label(item: &Result<Event, SyncBridgeError>) -> String {
    match item {
        Ok(event) => event_label(event),
        Err(error) => format!("error:{error}"),
    }
}

fn event_label(event: &Event) -> String {
    match event {
        Event::Text { delta } => format!("text:{delta}"),
        Event::Reasoning { delta } => format!("reasoning:{delta}"),
        Event::ToolCall { name, .. } => format!("tool:{name}"),
        Event::ToolResult { id, .. } => format!("result:{id}"),
        Event::FileChange(change) => format!("file:{}", change.path),
        Event::Compaction { .. } => "compaction".to_owned(),
        Event::Approval(approval) => format!("approval:{}", approval.tool),
        Event::Done { .. } => "done".to_owned(),
    }
}
