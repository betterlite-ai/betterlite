use std::collections::{BTreeMap, VecDeque};
use std::future::{self, Future};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_stream::stream;
use futures_core::Stream;
use futures_util::StreamExt as _;
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio::io::{Empty, Sink, empty};
use tokio::sync::SetOnce;

use crate::agent_api::args::{ResumeArgs, RunArgs, SessionArgs, StateInput};
use crate::agent_api::error::{AgentBuildError, AgentRunError};
use crate::context::{EndpointAccess, SessionContext, SessionSettings};
use crate::errors::HarnessError;
use crate::events::{Approval, Event, RunResult};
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
use crate::transformation::BaseHarnessConfig;
use crate::types::{Capabilities, Harness, JsonObject, PermissionMode, StopReason, Usage};

type Started = Result<(), HarnessError>;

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
    native: Arc<Mutex<Option<String>>>,
    fail_start: Arc<AtomicBool>,
    fail_stop: Arc<AtomicBool>,
}

impl Recording {
    pub(crate) fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    pub(crate) fn set_native(&self, native_session_id: Option<&str>) {
        *self.native.lock().unwrap() = native_session_id.map(str::to_owned);
    }

    pub(crate) fn set_fail_start(&self) {
        self.fail_start.store(true, Ordering::SeqCst);
    }

    pub(crate) fn set_fail_stop(&self) {
        self.fail_stop.store(true, Ordering::SeqCst);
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
    }
}

#[derive(Clone, Default)]
pub(crate) struct Plan {
    items: Arc<Mutex<VecDeque<Item>>>,
    pending: Arc<AtomicBool>,
    outcome: Arc<Mutex<Outcome>>,
}

impl Plan {
    pub(crate) fn push_event(&self, event: Event) {
        self.items.lock().unwrap().push_back(Item::Event(event));
    }

    pub(crate) fn push_failure(&self, error: HarnessError) {
        self.items.lock().unwrap().push_back(Item::Error(error));
    }

    pub(crate) fn set_pending(&self) {
        self.pending.store(true, Ordering::SeqCst);
    }

    pub(crate) fn set_outcome(&self, outcome: Outcome) {
        *self.outcome.lock().unwrap() = outcome;
    }

    fn take_items(&self) -> Vec<Item> {
        self.items.lock().unwrap().drain(..).collect()
    }

    fn is_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }

    fn apply_outcome<S>(&self, context: &mut SessionContext<S>) {
        let outcome = self.outcome.lock().unwrap().clone();
        if let Some(text) = outcome.final_text {
            context.outcome.final_text = text;
        }
        if let Some(output_json) = outcome.output_json {
            context.outcome.output_json = Some(output_json);
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Outcome {
    pub(crate) final_text: Option<String>,
    pub(crate) output_json: Option<String>,
}

enum Item {
    Event(Event),
    Error(HarnessError),
}

pub(crate) struct ScriptedHandler {
    config: TestConfig,
    plan: Plan,
    recording: Recording,
}

impl ScriptedHandler {
    fn record(
        &self,
        call: String,
        failing: bool,
        reason: &str,
    ) -> impl Future<Output = Started> + Send {
        self.recording.record(call);
        let failure = HarnessError::TurnFailed {
            reason: reason.to_owned(),
        };
        future::ready(if failing { Err(failure) } else { Ok(()) })
    }
}

impl BaseHarnessHandler for ScriptedHandler {
    type Config = TestConfig;

    fn config(&self) -> &TestConfig {
        &self.config
    }

    fn start<S>(&mut self, _context: &mut SessionContext<S>) -> impl Future<Output = Started> {
        let failing = self.recording.fail_start.load(Ordering::SeqCst);
        self.record("start".to_owned(), failing, "the scripted start failed")
    }

    fn turn<S>(
        &mut self,
        context: &mut SessionContext<S>,
        _prompt: &str,
    ) -> impl Stream<Item = Result<Event, HarnessError>> + Send {
        self.recording.record("turn".to_owned());
        self.plan.apply_outcome(context);
        let plan = self.plan.clone();
        stream! {
            for item in plan.take_items() {
                match item {
                    Item::Event(event) => yield Ok(event),
                    Item::Error(error) => yield Err(error),
                }
            }
            if plan.is_pending() {
                future::pending::<()>().await;
            }
        }
    }

    fn stop<S>(&mut self, _context: &mut SessionContext<S>) -> impl Future<Output = Started> {
        let failing = self.recording.fail_stop.load(Ordering::SeqCst);
        self.record("stop".to_owned(), failing, "the scripted stop failed")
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
        self.session_with(settings, ProxySettings::default())
    }

    pub(crate) fn session_with(
        &self,
        settings: SessionSettings,
        proxy: ProxySettings,
    ) -> TestSessionArgs {
        SessionArgs {
            harness: Harness::DeepAgents,
            sandbox: TestSandbox,
            parameters: SessionParameters {
                settings,
                install: false,
            },
            proxy,
            directory: PathBuf::from("/work"),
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
        let parameters = SessionParameters {
            settings,
            install: false,
        };
        ResumeArgs {
            state,
            sandbox: TestSandbox,
            parameters,
            proxy: ProxySettings::default(),
            directory: PathBuf::from("/work"),
            handler: self.recording.handler(&self.plan),
            endpoints: self.endpoints.endpoints(),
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

pub(crate) fn tool_call(name: &str) -> Event {
    Event::ToolCall {
        id: format!("call-{name}"),
        name: name.to_owned(),
        native_name: name.to_owned(),
        input: JsonObject::new(),
        builtin: false,
    }
}

pub(crate) fn approval(tool: &str) -> Event {
    Event::Approval(Approval {
        tool: tool.to_owned(),
        input: JsonObject::new(),
        decision: Arc::new(SetOnce::new()),
    })
}

pub(crate) fn result_with(text: &str) -> RunResult {
    RunResult {
        text: text.to_owned(),
        output: None,
        files: Vec::new(),
        events: Vec::new(),
        usage: Usage::default(),
        cost: Decimal::ZERO,
        stop_reason: StopReason::Done,
        session_id: "session".to_owned(),
    }
}

pub(crate) fn missing_runtime() -> HarnessError {
    HarnessError::InstallFailed(io::Error::new(
        io::ErrorKind::NotFound,
        "the scripted runtime is missing",
    ))
}

pub(crate) fn build_error<Value>(result: Result<Value, AgentBuildError>) -> AgentBuildError {
    match result {
        Ok(_) => panic!("the build succeeded"),
        Err(error) => error,
    }
}

pub(crate) fn run_error<Value>(result: Result<Value, AgentRunError>) -> AgentRunError {
    match result {
        Ok(_) => panic!("the run succeeded"),
        Err(error) => error,
    }
}

fn item_label(item: &Result<Event, SessionRuntimeError>) -> String {
    match item {
        Ok(Event::Text { delta }) => format!("text:{delta}"),
        Ok(Event::Reasoning { delta }) => format!("reasoning:{delta}"),
        Ok(Event::ToolCall { name, .. }) => format!("tool:{name}"),
        Ok(Event::ToolResult { id, .. }) => format!("result:{id}"),
        Ok(Event::FileChange(change)) => format!("file:{}", change.path),
        Ok(Event::Compaction { .. }) => "compaction".to_owned(),
        Ok(Event::Approval(approval)) => format!("approval:{}", approval.tool),
        Ok(Event::Done { .. }) => "done".to_owned(),
        Err(error) => format!("error:{error}"),
    }
}

pub(crate) fn labels(items: &[Result<Event, SessionRuntimeError>]) -> Vec<String> {
    items.iter().map(item_label).collect()
}

pub(crate) async fn drain<StreamSource>(
    stream: StreamSource,
) -> Vec<Result<Event, SessionRuntimeError>>
where
    StreamSource: Stream<Item = Result<Event, SessionRuntimeError>>,
{
    Box::pin(stream).collect().await
}
