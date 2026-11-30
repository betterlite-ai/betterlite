use std::collections::BTreeMap;
use std::fs;
use std::future::{Future, ready};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_sdk::call_setup::RequestMap;
use futures_core::Stream;
use futures_util::StreamExt as _;
use futures_util::stream;
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde::Deserialize;
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use url::Url;

use crate::context::{SessionContext, SessionSettings};
use crate::deepagents::transformation::config::DeepAgentsHarnessConfig;
use crate::endpoint::cost::{CostError, CostPerToken};
use crate::endpoint::random::{RandomBytes, SystemRandom};
use crate::endpoint::route::Route;
use crate::errors::HarnessError;
use crate::events::Event;
use crate::handlers::BaseHarnessHandler;
use crate::launcher::args::LaunchArgs;
use crate::relay::gateway::{GatewayRequest, GatewayResponse, GatewaySend};
use crate::relay::sdk::{SdkCallError, SdkCalls, SdkReply};
use crate::sandbox::Sandbox;
use crate::sandbox::local::LocalSandbox;
use crate::sandbox::local::process::PROCESS_KILL_GRACE;
use crate::serve::HARNESS_ENDPOINT_HOST;
use crate::session::SessionParameters;
use crate::session::routing::ProxySettings;
use crate::session_runtime::endpoint::ServedEndpoints;
use crate::types::{Harness, JsonObject, PermissionMode, Usage};

pub(crate) const GATEWAY_KEY: &str = "sk-gateway-key";
pub(crate) const SDK_KEY: &str = "sk-sdk";

const FAKE_CLAUDE: &str = include_str!("fakes/claude.sh");
const FAKE_CODEX: &str = include_str!("fakes/codex.sh");
const FAKE_OPENCODE: &str = include_str!("fakes/opencode.sh");
const FAKE_RECORD: &str = include_str!("fakes/record.sh");
const SYSTEM_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
const GATEWAY_BODY: &str = r#"{"id": "fake", "usage": {"input_tokens": 11, "output_tokens": 7}}"#;
const GATEWAY_COST: &str = "0.25";
const GATEWAY_BODY_LIMIT: usize = 1_048_576;

pub(crate) fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

#[derive(Deserialize)]
pub(crate) struct FakeRecord {
    pub(crate) argv: Vec<String>,
    pub(crate) url: String,
    pub(crate) token: String,
    pub(crate) status: String,
    pub(crate) prompt: String,
    pub(crate) env: String,
}

pub(crate) struct Fixture {
    _root: TempDir,
    pub(crate) bin: PathBuf,
    pub(crate) work: PathBuf,
    pub(crate) records: PathBuf,
    pub(crate) home: PathBuf,
    pub(crate) temp: PathBuf,
}

impl Fixture {
    pub(crate) fn new() -> Self {
        let root = TempDir::new().unwrap();
        let bin = root.path().join("bin");
        let work = root.path().join("work");
        let records = root.path().join("records");
        let home = root.path().join("home");
        let temp = root.path().join("temp");
        for directory in [&bin, &work, &records, &home, &temp] {
            fs::create_dir_all(directory).unwrap();
        }
        for (name, script) in [
            ("claude", FAKE_CLAUDE),
            ("codex", FAKE_CODEX),
            ("opencode", FAKE_OPENCODE),
            ("record.sh", FAKE_RECORD),
        ] {
            let path = bin.join(name);
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self {
            _root: root,
            bin,
            work,
            records,
            home,
            temp,
        }
    }

    pub(crate) fn sandbox(&self) -> Arc<LocalSandbox> {
        let mut environment = BTreeMap::new();
        environment.insert(
            String::from("PATH"),
            SecretString::from(format!("{}:{SYSTEM_PATH}", self.bin.display())),
        );
        environment.insert(
            String::from("HOME"),
            SecretString::from(self.home.display().to_string()),
        );
        environment.insert(
            String::from("FAKE_RECORD_DIR"),
            SecretString::from(self.records.display().to_string()),
        );
        Arc::new(
            LocalSandbox::new(
                &self.work,
                &environment,
                self.temp.clone(),
                PROCESS_KILL_GRACE,
            )
            .unwrap(),
        )
    }

    pub(crate) fn records(&self) -> Vec<FakeRecord> {
        fs::read_dir(&self.records)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("record"))
            })
            .map(|path| serde_json::from_slice(&fs::read(path).unwrap()).unwrap())
            .collect()
    }

    pub(crate) fn record(&self, prompt: &str) -> FakeRecord {
        self.records()
            .into_iter()
            .find(|record| record.prompt == prompt)
            .unwrap()
    }
}

pub(crate) fn mentions(record: &FakeRecord, needle: &str) -> bool {
    record.argv.iter().any(|argument| argument.contains(needle))
        || record.url.contains(needle)
        || record.token.contains(needle)
        || record.prompt.contains(needle)
        || record.env.contains(needle)
}

pub(crate) fn resumes(record: &FakeRecord, native_session: &str) -> bool {
    record
        .argv
        .windows(2)
        .any(|pair| pair[0] == "--resume" && pair[1] == native_session)
}

pub(crate) fn port(record: &FakeRecord) -> u16 {
    Url::parse(&record.url).unwrap().port().unwrap()
}

pub(crate) async fn connects(port: u16) -> bool {
    TcpStream::connect((HARNESS_ENDPOINT_HOST, port))
        .await
        .is_ok()
}

#[derive(Clone)]
pub(crate) struct GatewayCall {
    pub(crate) path: String,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

pub(crate) fn header<'call>(call: &'call GatewayCall, name: &str) -> Option<&'call str> {
    call.headers.get(name)?.to_str().ok()
}

pub(crate) struct FakeGateway {
    calls: Mutex<Vec<GatewayCall>>,
}

impl FakeGateway {
    pub(crate) fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }

    fn record(&self, call: GatewayCall) {
        self.calls.lock().unwrap().push(call);
    }

    pub(crate) fn calls(&self) -> Vec<GatewayCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl GatewaySend for FakeGateway {
    async fn send(&self, request: GatewayRequest) -> Result<GatewayResponse, TransportError> {
        self.record(GatewayCall {
            path: request.url.path().to_owned(),
            headers: request.headers,
            body: request.body,
        });
        Ok(GatewayResponse {
            status: 500_u16,
            headers: HeaderMap::new(),
            body: stream::empty().boxed(),
        })
    }
}

pub(crate) struct GatewayServer {
    pub(crate) gateway: Arc<FakeGateway>,
    pub(crate) base_url: String,
    _tasks: JoinSet<()>,
}

impl GatewayServer {
    pub(crate) async fn start() -> Self {
        let gateway = Arc::new(FakeGateway::new());
        let listener = TcpListener::bind((HARNESS_ENDPOINT_HOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new()
            .fallback(gateway_reply)
            .with_state(Arc::clone(&gateway));
        let mut tasks = JoinSet::new();
        let _task = tasks.spawn(async move {
            let _outcome = axum::serve(listener, app).await;
        });
        Self {
            gateway,
            base_url: format!("http://{HARNESS_ENDPOINT_HOST}:{port}"),
            _tasks: tasks,
        }
    }
}

async fn gateway_reply(State(gateway): State<Arc<FakeGateway>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, GATEWAY_BODY_LIMIT).await.unwrap_or_default();
    gateway.record(GatewayCall {
        path: parts.uri.path().to_owned(),
        headers: parts.headers,
        body: bytes.to_vec(),
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/json")
        .header("x-litellm-response-cost", GATEWAY_COST)
        .body(Body::from(GATEWAY_BODY))
        .unwrap()
}

pub(crate) struct RecordingSdk {
    calls: Mutex<Vec<(Route, RequestMap)>>,
    script: SdkAnswer,
}

enum SdkAnswer {
    Failing,
    Complete {
        body: JsonObject,
        hidden_cost: Decimal,
    },
}

impl RecordingSdk {
    fn with(script: SdkAnswer) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            script,
        }
    }

    pub(crate) fn failing() -> Self {
        Self::with(SdkAnswer::Failing)
    }

    pub(crate) fn complete(body: JsonObject, hidden_cost: Decimal) -> Self {
        Self::with(SdkAnswer::Complete { body, hidden_cost })
    }

    pub(crate) fn calls(&self) -> Vec<(Route, RequestMap)> {
        self.calls.lock().unwrap().clone()
    }

    fn answer(&self, route: Route, args: RequestMap) -> Result<SdkReply, SdkCallError> {
        self.calls.lock().unwrap().push((route, args));
        match &self.script {
            SdkAnswer::Failing => Err(SdkCallError {
                error_type: String::from("HarnessError"),
                message: String::from("the sdk fake must not be called"),
                status: Some(500),
            }),
            SdkAnswer::Complete { body, hidden_cost } => Ok(SdkReply::Complete {
                body: body.clone(),
                hidden_cost: Some(*hidden_cost),
            }),
        }
    }
}

#[async_trait]
impl SdkCalls for RecordingSdk {
    async fn messages(&self, args: RequestMap) -> Result<SdkReply, SdkCallError> {
        self.answer(Route::Messages, args)
    }

    async fn chat(&self, args: RequestMap) -> Result<SdkReply, SdkCallError> {
        self.answer(Route::Chat, args)
    }

    async fn responses(&self, args: RequestMap) -> Result<SdkReply, SdkCallError> {
        self.answer(Route::Responses, args)
    }
}

pub(crate) struct ZeroPrices;

impl CostPerToken for ZeroPrices {
    fn cost_per_token(
        &self,
        _model: &str,
        _input_tokens: u64,
        _output_tokens: u64,
    ) -> Result<Decimal, CostError> {
        Ok(Decimal::ZERO)
    }
}

pub(crate) fn served(
    calls: Arc<dyn SdkCalls>,
    gateway: Option<Arc<dyn GatewaySend>>,
) -> ServedEndpoints {
    let prices: Arc<dyn CostPerToken> = Arc::new(ZeroPrices);
    let random: Arc<dyn RandomBytes> = Arc::new(SystemRandom);
    ServedEndpoints {
        calls,
        gateway,
        prices,
        random,
    }
}

pub(crate) fn sdk_endpoints() -> ServedEndpoints {
    served(
        Arc::new(RecordingSdk::complete(
            object(r#"{"usage": {"input_tokens": 3, "output_tokens": 2}}"#),
            Decimal::new(5, 1),
        )),
        None,
    )
}

pub(crate) fn settings(model: Option<&str>) -> SessionSettings {
    SessionSettings {
        model: model.map(str::to_owned),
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

pub(crate) fn sdk_settings() -> SessionSettings {
    SessionSettings {
        model: Some(String::from("anthropic/test-model")),
        api_key: Some(SecretString::from(String::from(SDK_KEY))),
        ..settings(None)
    }
}

pub(crate) fn gateway_settings(base_url: &str) -> SessionSettings {
    SessionSettings {
        model: Some(String::from("litellm_proxy/team-group")),
        api_key: Some(SecretString::from(String::from(GATEWAY_KEY))),
        api_base: Some(base_url.to_owned()),
        metadata: object(r#"{"team": "qa"}"#),
        ..settings(None)
    }
}

pub(crate) fn structured_settings() -> SessionSettings {
    SessionSettings {
        output_schema: Some(object(
            r#"{"type": "object", "properties": {"city": {"type": "string"}, "country": {"type": "string"}}, "required": ["city", "country"]}"#,
        )),
        ..sdk_settings()
    }
}

pub(crate) fn capability_settings() -> SessionSettings {
    SessionSettings {
        disable_tools: vec![String::from("bash")],
        ..sdk_settings()
    }
}

pub(crate) fn deep_agents_settings() -> SessionSettings {
    SessionSettings {
        model: Some(String::from("openai/gpt-4o")),
        ..settings(None)
    }
}

pub(crate) fn launch_args(
    harness: Harness,
    fixture: &Fixture,
    settings: SessionSettings,
) -> LaunchArgs<Arc<LocalSandbox>> {
    LaunchArgs {
        harness,
        sandbox: fixture.sandbox(),
        parameters: SessionParameters {
            settings,
            install: false,
        },
        proxy: ProxySettings::default(),
        directory: fixture.work.clone(),
    }
}

const STUB_CONFIG: DeepAgentsHarnessConfig = DeepAgentsHarnessConfig;

pub(crate) struct StubDeepAgents;

impl BaseHarnessHandler for StubDeepAgents {
    type Config = DeepAgentsHarnessConfig;

    fn config(&self) -> &DeepAgentsHarnessConfig {
        &STUB_CONFIG
    }

    fn start<S>(
        &mut self,
        _context: &mut SessionContext<S>,
    ) -> impl Future<Output = Result<(), HarnessError>> + Send
    where
        S: Sandbox,
    {
        ready(Ok(()))
    }

    fn turn<S>(
        &mut self,
        context: &mut SessionContext<S>,
        prompt: &str,
    ) -> impl Stream<Item = Result<Event, HarnessError>> + Send
    where
        S: Sandbox,
    {
        context.outcome.final_text = prompt.to_owned();
        context.outcome.usage = Usage {
            input_tokens: 5,
            output_tokens: 6,
            calls: 1,
        };
        stream::iter([Ok(Event::Text {
            delta: prompt.to_owned(),
        })])
    }

    fn stop<S>(
        &mut self,
        _context: &mut SessionContext<S>,
    ) -> impl Future<Output = Result<(), HarnessError>> + Send
    where
        S: Sandbox,
    {
        ready(Ok(()))
    }

    fn native_session_id(&self) -> Option<String> {
        None
    }

    fn resume<S>(
        &mut self,
        _context: &mut SessionContext<S>,
        _native_session_id: &str,
    ) -> impl Future<Output = Result<(), HarnessError>> + Send
    where
        S: Sandbox,
    {
        ready(Ok(()))
    }
}

pub(crate) struct StartFails;

impl BaseHarnessHandler for StartFails {
    type Config = DeepAgentsHarnessConfig;

    fn config(&self) -> &DeepAgentsHarnessConfig {
        &STUB_CONFIG
    }

    fn start<S>(
        &mut self,
        _context: &mut SessionContext<S>,
    ) -> impl Future<Output = Result<(), HarnessError>> + Send
    where
        S: Sandbox,
    {
        ready(Err(HarnessError::InstallFailed(io::Error::other(
            "the handler start must fail",
        ))))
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
        ready(Ok(()))
    }

    fn native_session_id(&self) -> Option<String> {
        None
    }

    fn resume<S>(
        &mut self,
        _context: &mut SessionContext<S>,
        _native_session_id: &str,
    ) -> impl Future<Output = Result<(), HarnessError>> + Send
    where
        S: Sandbox,
    {
        ready(Ok(()))
    }
}
