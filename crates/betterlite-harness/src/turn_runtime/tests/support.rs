use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::{self, Future};
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_stream::stream;
use futures_core::Stream;
use futures_core::future::BoxFuture;
use futures_util::StreamExt as _;
use rust_decimal::Decimal;
use secrecy::SecretString;
use sha2::{Digest as _, Sha256};
use tokio::io::{Empty, Sink};
use tokio::sync::SetOnce;

use crate::context::{ApprovalHandler, EndpointAccess, SessionContext, SessionSettings};
use crate::errors::HarnessError;
use crate::events::{Approval, Decision, Event, FileChange, RunResult};
use crate::handlers::BaseHarnessHandler;
use crate::options::DeepAgentsOptions;
use crate::sandbox::{CompletedRun, Process, Sandbox, SandboxCommand};
use crate::session::{SessionConfig, SessionParameters};
use crate::session_runtime::AsyncSession;
use crate::session_runtime::endpoint::{
    EndpointRequest, RunningEndpoint, SessionEndpoints, UsageCounters,
};
use crate::session_runtime::error::SessionRuntimeError;
use crate::transformation::BaseHarnessConfig;
use crate::turn_runtime::control::TurnControl;
use crate::types::{
    Capabilities, Capability, FileChangeKind, Harness, JsonObject, PermissionMode, Usage,
};

pub(crate) type ScriptedSession = AsyncSession<ScriptedSandbox, ScriptedHandler, NoEndpoints>;
pub(crate) type Turned = Result<Event, HarnessError>;
pub(crate) type TurnItems = Vec<Result<Event, SessionRuntimeError>>;

pub(crate) struct TestConfig;

impl BaseHarnessConfig for TestConfig {
    type Options = DeepAgentsOptions;
    const HARNESS: Harness = Harness::DeepAgents;
    const USES_MODEL_ENDPOINT: bool = false;

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supported: BTreeSet::from([Capability::StructuredOutput, Capability::ToolApproval]),
            permission_modes: BTreeSet::from([PermissionMode::Full]),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Outcome {
    pub(crate) final_text: Option<String>,
    pub(crate) output_json: Option<String>,
    pub(crate) usage: Option<Usage>,
    pub(crate) cost: Option<Decimal>,
}

#[derive(Clone, Copy)]
pub(crate) enum ScriptError {
    TurnFailed,
    InstallFailed,
    CapabilityUnsupported,
}

impl ScriptError {
    fn build(self) -> HarnessError {
        match self {
            Self::TurnFailed => HarnessError::TurnFailed {
                reason: "the scripted turn failed".to_owned(),
            },
            Self::InstallFailed => HarnessError::InstallFailed(io::Error::new(
                io::ErrorKind::NotFound,
                "the scripted runtime is missing",
            )),
            Self::CapabilityUnsupported => HarnessError::CapabilityUnsupported {
                harness: Harness::DeepAgents,
                capability: Capability::CustomTools,
            },
        }
    }
}

#[derive(Clone)]
pub(crate) enum Item {
    Event(Event),
    Error(ScriptError),
    CancelThen(Event),
    CancelThenError(ScriptError),
    CancelThenEnd,
}

pub(crate) type Plan = Arc<PlanState>;

#[derive(Default)]
pub(crate) struct PlanState {
    items: Mutex<VecDeque<Item>>,
    pending: AtomicBool,
    dropped: AtomicUsize,
    completed: AtomicBool,
    calls: Mutex<Vec<String>>,
    native: Mutex<Option<String>>,
    outcome: Mutex<Outcome>,
    control: Mutex<Option<TurnControl>>,
}

impl PlanState {
    pub(crate) fn push(&self, item: Item) {
        self.items.lock().unwrap().push_back(item);
    }

    pub(crate) fn set_pending(&self, pending: bool) {
        self.pending.store(pending, Ordering::SeqCst);
    }

    pub(crate) fn dropped(&self) -> usize {
        self.dropped.load(Ordering::SeqCst)
    }

    pub(crate) fn completed(&self) -> bool {
        self.completed.load(Ordering::SeqCst)
    }

    pub(crate) fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    pub(crate) fn set_native(&self, native: Option<&str>) {
        *self.native.lock().unwrap() = native.map(str::to_owned);
    }

    pub(crate) fn set_outcome(&self, outcome: Outcome) {
        *self.outcome.lock().unwrap() = outcome;
    }

    pub(crate) fn set_control(&self, control: &TurnControl) {
        *self.control.lock().unwrap() = Some(control.clone());
    }

    fn record_call(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }

    fn take_items(&self) -> Vec<Item> {
        self.items.lock().unwrap().drain(..).collect()
    }

    fn is_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }

    fn mark_completed(&self) {
        self.completed.store(true, Ordering::SeqCst);
    }

    fn cancel(&self) {
        if let Some(control) = self.control.lock().unwrap().as_ref() {
            control.cancel();
        }
    }

    fn apply_outcome<S>(&self, context: &mut SessionContext<S>) {
        let outcome = self.outcome.lock().unwrap().clone();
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

struct DropFlag(Plan);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

struct DropCounter(Arc<AtomicUsize>);

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

pub(crate) struct ScriptedHandler {
    config: TestConfig,
    plan: Plan,
}

impl BaseHarnessHandler for ScriptedHandler {
    type Config = TestConfig;

    fn config(&self) -> &TestConfig {
        &self.config
    }

    fn start<S>(
        &mut self,
        _context: &mut SessionContext<S>,
    ) -> impl Future<Output = Result<(), HarnessError>> + Send {
        self.plan.record_call("start".to_owned());
        future::ready(Ok(()))
    }

    fn turn<S>(
        &mut self,
        context: &mut SessionContext<S>,
        _prompt: &str,
    ) -> impl Stream<Item = Turned> + Send {
        let plan = Arc::clone(&self.plan);
        plan.apply_outcome(context);
        let guard = DropFlag(Arc::clone(&plan));
        stream! {
            let _guard = guard;
            for item in plan.take_items() {
                match item {
                    Item::Event(event) => yield Ok(event),
                    Item::Error(error) => yield Err(error.build()),
                    Item::CancelThen(event) => {
                        plan.cancel();
                        yield Ok(event);
                    }
                    Item::CancelThenError(error) => {
                        plan.cancel();
                        yield Err(error.build());
                    }
                    Item::CancelThenEnd => {
                        plan.cancel();
                        break;
                    }
                }
            }
            if plan.is_pending() {
                future::pending::<()>().await;
            }
            plan.mark_completed();
        }
    }

    fn stop<S>(
        &mut self,
        _context: &mut SessionContext<S>,
    ) -> impl Future<Output = Result<(), HarnessError>> + Send {
        self.plan.record_call("stop".to_owned());
        future::ready(Ok(()))
    }

    fn native_session_id(&self) -> Option<String> {
        self.plan.native.lock().unwrap().clone()
    }

    fn resume<S>(
        &mut self,
        _context: &mut SessionContext<S>,
        native_session_id: &str,
    ) -> impl Future<Output = Result<(), HarnessError>> + Send {
        self.plan.record_call(format!("resume:{native_session_id}"));
        future::ready(Ok(()))
    }
}

#[derive(Clone, Default)]
pub(crate) struct ScriptedSandbox {
    files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    snapshots: Arc<AtomicUsize>,
    fail_snapshot: Arc<AtomicBool>,
}

impl ScriptedSandbox {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn write_file(&self, path: &str, data: &str) {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_owned(), data.as_bytes().to_vec());
    }

    pub(crate) fn remove_file(&self, path: &str) {
        self.files.lock().unwrap().remove(path);
    }

    pub(crate) fn snapshots(&self) -> usize {
        self.snapshots.load(Ordering::SeqCst)
    }

    pub(crate) fn set_fail_snapshot(&self, fail: bool) {
        self.fail_snapshot.store(fail, Ordering::SeqCst);
    }
}

impl Sandbox for ScriptedSandbox {
    type Process = NoProcess;

    fn workdir(&self) -> &str {
        "/work"
    }

    fn exec(
        &self,
        _command: &SandboxCommand,
    ) -> impl Future<Output = Result<NoProcess, HarnessError>> + Send {
        future::ready(Err(HarnessError::SessionClosed))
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
        path: &str,
        max_bytes: usize,
    ) -> impl Future<Output = Result<Vec<u8>, HarnessError>> + Send {
        let files = self.files.lock().unwrap();
        let Some(data) = files.get(path) else {
            let source = io::Error::new(
                io::ErrorKind::NotFound,
                format!("{path} is not in the scripted sandbox"),
            );
            return future::ready(Err(HarnessError::Sandbox { source }));
        };
        let bytes = data.iter().copied().take(max_bytes).collect::<Vec<u8>>();
        future::ready(Ok(bytes))
    }

    fn write(
        &self,
        path: &str,
        data: &[u8],
    ) -> impl Future<Output = Result<(), HarnessError>> + Send {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_owned(), data.to_vec());
        future::ready(Ok(()))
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
        self.snapshots.fetch_add(1, Ordering::SeqCst);
        if self.fail_snapshot.load(Ordering::SeqCst) {
            let error = HarnessError::Sandbox {
                source: io::Error::other("the scripted snapshot failed"),
            };
            return future::ready(Err(error));
        }
        let snapshot = self
            .files
            .lock()
            .unwrap()
            .iter()
            .map(|(path, data)| (path.clone(), hex::encode(Sha256::digest(data))))
            .collect();
        future::ready(Ok(snapshot))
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

pub(crate) struct NoEndpoints;

impl SessionEndpoints for NoEndpoints {
    type Running = NoRunning;

    fn open(
        &self,
        _request: EndpointRequest,
    ) -> impl Future<Output = Result<NoRunning, SessionRuntimeError>> + Send {
        let error = SessionRuntimeError::Endpoint {
            source: io::Error::other("the scripted session opens no endpoint"),
        };
        future::ready(Err(error))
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

pub(crate) fn build(
    sandbox: &ScriptedSandbox,
    plan: &Plan,
    settings: &SessionSettings,
) -> ScriptedSession {
    let config = SessionConfig {
        harness: Harness::DeepAgents,
        sandbox: sandbox.clone(),
        parameters: SessionParameters {
            settings: settings.clone(),
            install: false,
        },
    };
    let handler = ScriptedHandler {
        config: TestConfig,
        plan: Arc::clone(plan),
    };
    AsyncSession::new(config, handler, NoEndpoints, None, true).unwrap()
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

pub(crate) fn file_change(path: &str, kind: FileChangeKind) -> Event {
    Event::FileChange(FileChange {
        path: path.to_owned(),
        kind,
        diff: None,
    })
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

pub(crate) fn callback(answer: bool) -> ApprovalHandler {
    Arc::new(move |_approval: Approval| -> BoxFuture<'static, bool> {
        Box::pin(async move { answer })
    })
}

pub(crate) fn panicking_callback() -> ApprovalHandler {
    Arc::new(|_approval: Approval| -> BoxFuture<'static, bool> {
        Box::pin(async {
            panic!("the scripted on_approval panicked");
        })
    })
}

pub(crate) fn pending_callback(
    started: &Arc<AtomicUsize>,
    aborted: &Arc<AtomicUsize>,
) -> ApprovalHandler {
    let started = Arc::clone(started);
    let aborted = Arc::clone(aborted);
    Arc::new(move |_approval: Approval| -> BoxFuture<'static, bool> {
        started.fetch_add(1, Ordering::SeqCst);
        let guard = DropCounter(Arc::clone(&aborted));
        Box::pin(async move {
            let _guard = guard;
            future::pending::<bool>().await
        })
    })
}

pub(crate) async fn next_item<TurnStream>(
    stream: &mut Pin<Box<TurnStream>>,
) -> Result<Event, SessionRuntimeError>
where
    TurnStream: Stream<Item = Result<Event, SessionRuntimeError>>,
{
    match tokio::time::timeout(Duration::ZERO, stream.next()).await {
        Ok(Some(item)) => item,
        Ok(None) => panic!("the turn ended before the expected event"),
        Err(_elapsed) => panic!("the turn paused before the expected event"),
    }
}

pub(crate) async fn drive_until<TurnStream, Condition>(
    stream: &mut Pin<Box<TurnStream>>,
    done: Condition,
) where
    TurnStream: Stream<Item = Result<Event, SessionRuntimeError>>,
    Condition: Fn() -> bool,
{
    for _ in 0..100_u32 {
        if done() {
            return;
        }
        match tokio::time::timeout(Duration::ZERO, stream.next()).await {
            Ok(Some(_item)) => {}
            Ok(None) => panic!("the turn ended before the expected state"),
            Err(_elapsed) => tokio::task::yield_now().await,
        }
    }
    panic!("the turn did not reach the expected state after 100 polls");
}

pub(crate) async fn drain<TurnStream>(stream: TurnStream) -> TurnItems
where
    TurnStream: Stream<Item = Result<Event, SessionRuntimeError>>,
{
    Box::pin(stream).collect().await
}

pub(crate) fn file_changes(items: &TurnItems) -> Vec<FileChange> {
    items
        .iter()
        .filter_map(|item| match item {
            Ok(Event::FileChange(change)) => Some(change.clone()),
            Ok(
                Event::Text { .. }
                | Event::Reasoning { .. }
                | Event::ToolCall { .. }
                | Event::ToolResult { .. }
                | Event::Compaction { .. }
                | Event::Approval(_)
                | Event::Done { .. },
            )
            | Err(_) => None,
        })
        .collect()
}

pub(crate) fn done_result(items: &TurnItems) -> &RunResult {
    let Some(Ok(Event::Done { result })) = items.last() else {
        panic!("the turn did not end with a Done event");
    };
    result
}
