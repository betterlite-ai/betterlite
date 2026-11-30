use std::collections::{BTreeMap, BTreeSet};
use std::future::{self, Future};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_sdk::call_setup::RequestMap;
use futures_core::Stream;
use futures_util::stream;
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio::io::{Empty, Sink};
use tokio::net::TcpStream;

use crate::context::{EndpointAccess, SessionContext, SessionSettings, TurnOutcome};
use crate::endpoint::cost::{CostError, CostPerToken};
use crate::endpoint::random::RandomBytes;
use crate::errors::HarnessError;
use crate::events::{Event, RunResult};
use crate::handlers::BaseHarnessHandler;
use crate::options::DeepAgentsOptions;
use crate::relay::sdk::{SdkCallError, SdkCalls, SdkReply};
use crate::sandbox::{CompletedRun, Process, Sandbox, SandboxCommand};
use crate::serve::HARNESS_ENDPOINT_HOST;
use crate::session::{SessionConfig, SessionParameters};
use crate::session_runtime::AsyncSession;
use crate::session_runtime::endpoint::{
    EndpointRequest, RunningEndpoint, SessionEndpoints, UsageCounters,
};
use crate::session_runtime::error::SessionRuntimeError;
use crate::transformation::BaseHarnessConfig;
use crate::types::{
    Capabilities, Capability, Harness, JsonObject, PermissionMode, StopReason, Usage,
};

pub(crate) struct TestConfig;

impl BaseHarnessConfig for TestConfig {
    type Options = DeepAgentsOptions;
    const HARNESS: Harness = Harness::DeepAgents;

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supported: BTreeSet::from([Capability::History, Capability::Resume]),
            permission_modes: BTreeSet::from([PermissionMode::Full]),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Recording {
    call_log: Arc<Mutex<Vec<String>>>,
    native: Arc<Mutex<Option<String>>>,
    history: Arc<Mutex<Vec<JsonObject>>>,
    fail_start: Arc<AtomicBool>,
    fail_resume: Arc<AtomicBool>,
    fail_stop: Arc<AtomicBool>,
}

impl Recording {
    pub(crate) fn calls(&self) -> Vec<String> {
        self.call_log.lock().unwrap().clone()
    }

    pub(crate) fn set_native(&self, native_session_id: Option<&str>) {
        *self.native.lock().unwrap() = native_session_id.map(str::to_owned);
    }

    pub(crate) fn set_history(&self, entries: Vec<JsonObject>) {
        *self.history.lock().unwrap() = entries;
    }

    pub(crate) fn set_fail_start(&self, fail: bool) {
        self.fail_start.store(fail, Ordering::SeqCst);
    }

    pub(crate) fn set_fail_resume(&self, fail: bool) {
        self.fail_resume.store(fail, Ordering::SeqCst);
    }

    pub(crate) fn set_fail_stop(&self, fail: bool) {
        self.fail_stop.store(fail, Ordering::SeqCst);
    }

    pub(crate) fn handler(&self) -> RecordingHandler {
        RecordingHandler {
            config: TestConfig,
            recording: self.clone(),
        }
    }
}

pub(crate) struct RecordingHandler {
    config: TestConfig,
    recording: Recording,
}

impl BaseHarnessHandler for RecordingHandler {
    type Config = TestConfig;

    fn config(&self) -> &TestConfig {
        &self.config
    }

    fn start<S>(
        &mut self,
        _context: &mut SessionContext<S>,
    ) -> impl Future<Output = Result<(), HarnessError>> + Send
    where
        S: Sandbox,
    {
        self.recording
            .call_log
            .lock()
            .unwrap()
            .push("start".to_owned());
        let failing = self.recording.fail_start.load(Ordering::SeqCst);
        future::ready(if failing {
            Err(HarnessError::TurnFailed {
                reason: "start failed".to_owned(),
            })
        } else {
            Ok(())
        })
    }

    fn turn<S>(
        &mut self,
        _context: &mut SessionContext<S>,
        _prompt: &str,
    ) -> impl Stream<Item = Result<Event, HarnessError>> + Send
    where
        S: Sandbox,
    {
        stream::empty()
    }

    fn stop<S>(
        &mut self,
        _context: &mut SessionContext<S>,
    ) -> impl Future<Output = Result<(), HarnessError>> + Send
    where
        S: Sandbox,
    {
        self.recording
            .call_log
            .lock()
            .unwrap()
            .push("stop".to_owned());
        let failing = self.recording.fail_stop.load(Ordering::SeqCst);
        future::ready(if failing {
            Err(HarnessError::TurnFailed {
                reason: "stop failed".to_owned(),
            })
        } else {
            Ok(())
        })
    }

    fn native_session_id(&self) -> Option<String> {
        self.recording.native.lock().unwrap().clone()
    }

    fn resume<S>(
        &mut self,
        _context: &mut SessionContext<S>,
        native_session_id: &str,
    ) -> impl Future<Output = Result<(), HarnessError>> + Send
    where
        S: Sandbox,
    {
        self.recording
            .call_log
            .lock()
            .unwrap()
            .push(format!("resume:{native_session_id}"));
        let failing = self.recording.fail_resume.load(Ordering::SeqCst);
        future::ready(if failing {
            Err(HarnessError::TurnFailed {
                reason: "resume failed".to_owned(),
            })
        } else {
            Ok(())
        })
    }

    fn history<S>(
        &self,
        _context: &SessionContext<S>,
    ) -> impl Future<Output = Result<Vec<JsonObject>, HarnessError>> + Send
    where
        S: Sync,
    {
        let entries = self.recording.history.lock().unwrap().clone();
        future::ready(Ok(entries))
    }
}

#[derive(Clone)]
pub(crate) struct TestSandbox {
    workdir: String,
}

impl TestSandbox {
    pub(crate) fn new(workdir: &str) -> Self {
        Self {
            workdir: workdir.to_owned(),
        }
    }
}

impl Sandbox for TestSandbox {
    type Process = NoProcess;

    fn workdir(&self) -> &str {
        &self.workdir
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
    open_count: Arc<AtomicUsize>,
    stop_count: Arc<AtomicUsize>,
    fail_open: Arc<AtomicBool>,
    fail_stop: Arc<AtomicBool>,
    open_requests: Arc<Mutex<Vec<EndpointRequest>>>,
    counters: Arc<Mutex<UsageCounters>>,
}

impl EndpointLog {
    pub(crate) fn opens(&self) -> usize {
        self.open_count.load(Ordering::SeqCst)
    }

    pub(crate) fn stops(&self) -> usize {
        self.stop_count.load(Ordering::SeqCst)
    }

    pub(crate) fn requests(&self) -> Vec<EndpointRequest> {
        self.open_requests.lock().unwrap().clone()
    }

    pub(crate) fn set_counters(&self, counters: UsageCounters) {
        *self.counters.lock().unwrap() = counters;
    }

    pub(crate) fn set_fail_open(&self, fail: bool) {
        self.fail_open.store(fail, Ordering::SeqCst);
    }

    pub(crate) fn set_fail_stop(&self, fail: bool) {
        self.fail_stop.store(fail, Ordering::SeqCst);
    }

    pub(crate) fn fake(&self) -> FakeEndpoints {
        FakeEndpoints { log: self.clone() }
    }
}

pub(crate) struct FakeEndpoints {
    log: EndpointLog,
}

impl SessionEndpoints for FakeEndpoints {
    type Running = FakeRunning;

    fn open(
        &self,
        request: EndpointRequest,
    ) -> impl Future<Output = Result<FakeRunning, SessionRuntimeError>> + Send {
        self.log.open_count.fetch_add(1, Ordering::SeqCst);
        if self.log.fail_open.load(Ordering::SeqCst) {
            let error = io::Error::other("the fake endpoint refused to open");
            return future::ready(Err(SessionRuntimeError::Endpoint { source: error }));
        }
        let model = request.model.clone();
        self.log.open_requests.lock().unwrap().push(request);
        let access = EndpointAccess {
            url: "http://127.0.0.1:41234".to_owned(),
            port: 41_234,
            token: SecretString::from("sk-session-token".to_owned()),
            model,
        };
        future::ready(Ok(FakeRunning {
            access,
            counters: Arc::clone(&self.log.counters),
            stops: Arc::clone(&self.log.stop_count),
            fail_stop: Arc::clone(&self.log.fail_stop),
        }))
    }
}

pub(crate) struct FakeRunning {
    access: EndpointAccess,
    counters: Arc<Mutex<UsageCounters>>,
    stops: Arc<AtomicUsize>,
    fail_stop: Arc<AtomicBool>,
}

impl RunningEndpoint for FakeRunning {
    fn access(&self) -> EndpointAccess {
        self.access.clone()
    }

    fn usage_counters(&self) -> UsageCounters {
        *self.counters.lock().unwrap()
    }

    fn stop(&mut self) -> impl Future<Output = Result<(), SessionRuntimeError>> + Send {
        self.stops.fetch_add(1, Ordering::SeqCst);
        if self.fail_stop.load(Ordering::SeqCst) {
            let error = io::Error::other("the fake endpoint refused to stop");
            return future::ready(Err(SessionRuntimeError::Endpoint { source: error }));
        }
        future::ready(Ok(()))
    }
}

pub(crate) struct NoCalls;

#[async_trait]
impl SdkCalls for NoCalls {
    async fn messages(&self, _args: RequestMap) -> Result<SdkReply, SdkCallError> {
        let error = SdkCallError {
            error_type: "HarnessError".to_owned(),
            message: "the endpoint test should not call the sdk".to_owned(),
            status: Some(500),
        };
        Err(error)
    }

    async fn chat(&self, _args: RequestMap) -> Result<SdkReply, SdkCallError> {
        let error = SdkCallError {
            error_type: "HarnessError".to_owned(),
            message: "the endpoint test should not call the sdk".to_owned(),
            status: Some(500),
        };
        Err(error)
    }

    async fn responses(&self, _args: RequestMap) -> Result<SdkReply, SdkCallError> {
        let error = SdkCallError {
            error_type: "HarnessError".to_owned(),
            message: "the endpoint test should not call the sdk".to_owned(),
            status: Some(500),
        };
        Err(error)
    }
}

pub(crate) struct ZeroPrices;

impl CostPerToken for ZeroPrices {
    fn cost_per_token(
        &self,
        _model: &str,
        _input: u64,
        _output: u64,
    ) -> Result<Decimal, CostError> {
        Ok(Decimal::ZERO)
    }
}

pub(crate) struct FixedRandom;

impl RandomBytes for FixedRandom {
    fn fill(&self, buffer: &mut [u8]) -> Result<(), getrandom::Error> {
        buffer.fill(0x2a);
        Ok(())
    }
}

pub(crate) type TestSession = AsyncSession<TestSandbox, RecordingHandler, FakeEndpoints>;

pub(crate) fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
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

pub(crate) fn config(harness: Harness, settings: SessionSettings) -> SessionConfig<TestSandbox> {
    SessionConfig {
        harness,
        sandbox: TestSandbox::new("/work"),
        parameters: SessionParameters {
            settings,
            install: false,
        },
    }
}

pub(crate) fn context(harness: Harness, settings: SessionSettings) -> SessionContext<()> {
    SessionContext {
        harness,
        sandbox: (),
        session_id: "session".to_owned(),
        settings,
        outcome: TurnOutcome::default(),
        endpoint: None,
    }
}

pub(crate) fn build(
    harness: Harness,
    settings: &SessionSettings,
    recording: &Recording,
    endpoints: &EndpointLog,
    resume_from: Option<&str>,
) -> Result<TestSession, SessionRuntimeError> {
    AsyncSession::new(
        config(harness, settings.clone()),
        recording.handler(),
        endpoints.fake(),
        resume_from.map(str::to_owned),
        true,
    )
}

pub(crate) fn result(usage: Usage, cost: Decimal) -> RunResult {
    RunResult {
        text: String::new(),
        output: None,
        files: Vec::new(),
        events: Vec::new(),
        usage,
        cost,
        stop_reason: StopReason::Done,
        session_id: "session".to_owned(),
    }
}

pub(crate) fn request(model: Option<&str>) -> EndpointRequest {
    EndpointRequest {
        harness: Harness::ClaudeCode,
        model: model.map(str::to_owned),
        gateway: None,
        api_key: None,
        api_base: None,
        metadata: JsonObject::new(),
    }
}

pub(crate) fn served_endpoints() -> ServedEndpoints {
    let calls: Arc<dyn SdkCalls> = Arc::new(NoCalls);
    let prices: Arc<dyn CostPerToken> = Arc::new(ZeroPrices);
    let random: Arc<dyn RandomBytes> = Arc::new(FixedRandom);
    ServedEndpoints {
        calls,
        gateway: None,
        prices,
        random,
    }
}

pub(crate) async fn connects(port: u16) -> bool {
    TcpStream::connect((HARNESS_ENDPOINT_HOST, port))
        .await
        .is_ok()
}
