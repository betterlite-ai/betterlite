#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_server_management::proxy_request_contracts::coordination_redis::BoolOrText;
use betterlite_server_management::python_hooks::{HooksError, PythonHooks};
use betterlite_server_ops::coord_redis_boot::settings::CoordinationGeneralSettings;
use betterlite_server_ops::hooks::mcp_semantic_filter::SemanticFilterRuntime;
use rust_decimal::Decimal;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::MakeWriter;

use crate::job_scheduler::BoxFuture;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::config_source::CliValues;
use crate::lifespan::error::LifespanError;
use crate::lifespan::initialize::CliModelConfig;
use crate::lifespan::ports::{
    AgentGrantMigration, ProxyServe, ServeError, ShutdownStep, ShutdownSteps, StartupStep,
    StartupSteps, StepError, TracingSession,
};
use crate::lifespan::startup::filter;
use crate::lifespan::{
    LifespanInputs, SemanticFilterStartup, StartupHookError, StartupHooks, run_proxy,
};
use crate::verbose_levels::LevelPlan;

mod config_source_cases;
mod initialize_cases;
mod lifecycle_cases;

const BASE_CONFIG: &str = "general_settings:\n  master_key: sk-test\n";
const TTL_CONFIG: &str = "general_settings:\n  master_key: sk-test\n  user_api_key_cache_ttl: 30\n";
const TTL_FILE_CONFIG: &str =
    "general_settings:\n  master_key: sk-file\n  user_api_key_cache_ttl: 42\n";
const TRACING_CONFIG: &str =
    "general_settings:\n  master_key: sk-test\n  tracing:\n    store: clickhouse\n";
const WORKER_OBJECT: &str = r#"{"model": "gpt-cli", "alias": "cli", "api_version": "2024-01-01", "max_budget": 12.5, "telemetry": true}"#;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    Yes,
    No,
}

impl Answer {
    fn is_yes(self) -> bool {
        matches!(self, Self::Yes)
    }
}

#[derive(Clone, Copy)]
enum GrantAnswer {
    Rows(AgentGrantMigration),
    Failed,
}

#[derive(Clone, Copy)]
enum Langfuse {
    Absent,
    Flushed,
    Incomplete,
    Failed,
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
    fn push(&self, entry: &str) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry.to_owned());
    }

    fn entries(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[derive(Clone, Default)]
struct OutputBuffer(Arc<Mutex<Vec<u8>>>);

impl OutputBuffer {
    fn text(&self) -> String {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        String::from_utf8(bytes).unwrap()
    }
}

impl Write for OutputBuffer {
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

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    fn contents(&self) -> String {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        String::from_utf8(bytes).unwrap()
    }
}

impl Write for LogBuffer {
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

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self::Writer {
        self.clone()
    }
}

fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buffer.clone())
        .with_max_level(Level::TRACE)
        .without_time()
        .with_ansi(false)
        .finish();
    let guard = set_default(subscriber);
    (buffer, guard)
}

fn load_config(source: &str) -> Config {
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    ConfigLoader { lookup }.load(source).unwrap()
}

fn write_file(directory: &tempfile::TempDir, name: &str, text: &str) -> String {
    let path = directory.path().join(name);
    std::fs::write(&path, text).unwrap();
    path.to_str().unwrap().to_owned()
}

fn filter_block(mut config: Config, block: ConfigValue) -> Config {
    let mut settings = ConfigObject::new();
    settings.insert("mcp_semantic_tool_filter".to_owned(), block);
    config
        .document
        .values
        .insert("litellm_settings".to_owned(), ConfigValue::Object(settings));
    config
}

fn filter_config(enabled: bool) -> Config {
    let mut block = ConfigObject::new();
    block.insert("enabled".to_owned(), ConfigValue::Bool(enabled));
    filter_block(load_config(BASE_CONFIG), ConfigValue::Object(block))
}

fn called(outcome: &Outcome, entry: &str) -> bool {
    outcome.entries.iter().any(|item| item.as_str() == entry)
}

fn position(entries: &[String], entry: &str) -> usize {
    entries
        .iter()
        .position(|item| item.as_str() == entry)
        .unwrap()
}

fn assert_entries(outcome: &Outcome, expected: &[&str]) {
    let actual: Vec<&str> = outcome.entries.iter().map(String::as_str).collect();
    assert_eq!(actual.as_slice(), expected);
}

struct FakeTracing {
    log: Log,
    closes: Answer,
}

impl TracingSession for FakeTracing {
    fn close(&self) -> BoxFuture<'_, Result<(), StepError>> {
        self.log.push("tracing_close");
        let closes = self.closes;
        Box::pin(async move {
            if closes.is_yes() {
                Ok(())
            } else {
                Err(StepError::new(
                    "tracing close",
                    io::Error::other("client stopped"),
                ))
            }
        })
    }
}

struct RecordingStartup {
    log: Log,
    database: Answer,
    model_info: Answer,
    usage_redis: Answer,
    buffer_redis: Answer,
    tracing: Answer,
    tracing_close: Answer,
    budget: Decimal,
    buffer_flag: Option<BoolOrText>,
    steps_that_fail: Mutex<Vec<StartupStep>>,
    password_error: Mutex<Option<&'static str>>,
    grants: Mutex<VecDeque<GrantAnswer>>,
}

impl RecordingStartup {
    fn new(log: &Log) -> Self {
        Self {
            log: log.clone(),
            database: Answer::No,
            model_info: Answer::No,
            usage_redis: Answer::No,
            buffer_redis: Answer::No,
            tracing: Answer::No,
            tracing_close: Answer::Yes,
            budget: Decimal::ZERO,
            buffer_flag: None,
            steps_that_fail: Mutex::new(Vec::new()),
            password_error: Mutex::new(None),
            grants: Mutex::new(VecDeque::new()),
        }
    }
}

impl StartupSteps for RecordingStartup {
    fn apply_verbose_levels(&self, plan: LevelPlan) {
        let package = plan.package;
        self.log.push(&format!("apply_verbose_levels {package:?}"));
    }

    fn coordination_settings(&self) -> CoordinationGeneralSettings {
        CoordinationGeneralSettings {
            coordination_redis: None,
            use_redis_transaction_buffer: self.buffer_flag.clone(),
        }
    }

    fn max_budget(&self) -> Decimal {
        self.budget
    }

    fn database_setup(&self) -> BoxFuture<'_, Result<bool, StepError>> {
        self.log.push("database_setup");
        let database = self.database;
        Box::pin(async move { Ok(database.is_yes()) })
    }

    fn password_migration(&self) -> BoxFuture<'_, Result<String, StepError>> {
        self.log.push("password_migration");
        let failure = *self.password_error.lock().unwrap();
        Box::pin(async move {
            match failure {
                Some(message) => Err(StepError::new(
                    "password_migration",
                    io::Error::other(message),
                )),
                None => Ok("2 passwords migrated".to_owned()),
            }
        })
    }

    fn agent_grant_migration(&self) -> BoxFuture<'_, Result<AgentGrantMigration, StepError>> {
        self.log.push("agent_grant_migration");
        let answer = self.grants.lock().unwrap().pop_front();
        Box::pin(async move {
            match answer {
                Some(GrantAnswer::Rows(rows)) => Ok(rows),
                Some(GrantAnswer::Failed) => Err(StepError::new(
                    "agent_grant_migration",
                    io::Error::other("registry unavailable"),
                )),
                None => Ok(AgentGrantMigration {
                    rewritten: 0,
                    missed: 0,
                }),
            }
        })
    }

    fn select_usage_redis(&self) -> BoxFuture<'_, Result<bool, StepError>> {
        self.log.push("select_usage_redis");
        let usage = self.usage_redis;
        Box::pin(async move { Ok(usage.is_yes()) })
    }

    fn build_buffer_redis(&self) -> BoxFuture<'_, Result<bool, StepError>> {
        self.log.push("build_buffer_redis");
        let buffer = self.buffer_redis;
        Box::pin(async move { Ok(buffer.is_yes()) })
    }

    fn jwt_auth<'a>(
        &'a self,
        cache: &'a Arc<GatewayAuthCache>,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        let memory = cache.memory_ttl();
        let redis = cache.redis_ttl();
        self.log
            .push(&format!("jwt_auth memory={memory:?} redis={redis:?}"));
        Box::pin(async { Ok(()) })
    }

    fn install_cli_model<'a>(
        &'a self,
        model: &'a CliModelConfig,
    ) -> BoxFuture<'a, Result<(), StepError>> {
        let model_name = &model.model;
        let timeout = model.params.request_timeout;
        let drop_params = model.general.drop_params;
        let function_prompt = model.general.add_function_to_prompt;
        let budget = model.general.max_budget;
        self.log.push(&format!(
            "install_cli_model model={model_name:?} timeout={timeout:?} drop={drop_params} prompt={function_prompt} budget={budget:?}"
        ));
        Box::pin(async { Ok(()) })
    }

    fn model_info_refresh(&self) -> BoxFuture<'_, Result<bool, StepError>> {
        self.log.push("model_info_refresh");
        let model_info = self.model_info;
        Box::pin(async move { Ok(model_info.is_yes()) })
    }

    fn start_tracing(&self) -> BoxFuture<'_, Result<Option<Box<dyn TracingSession>>, StepError>> {
        self.log.push("start_tracing");
        if self.tracing.is_yes() {
            let session: Box<dyn TracingSession> = Box::new(FakeTracing {
                log: self.log.clone(),
                closes: self.tracing_close,
            });
            return Box::pin(async move { Ok(Some(session)) });
        }
        Box::pin(async { Ok(None) })
    }

    fn run(&self, step: StartupStep) -> BoxFuture<'_, Result<(), StepError>> {
        self.log.push(&format!("step {step:?}"));
        let fails = self.steps_that_fail.lock().unwrap().contains(&step);
        Box::pin(async move {
            if fails {
                Err(StepError::new(
                    "startup step",
                    io::Error::other("step failed"),
                ))
            } else {
                Ok(())
            }
        })
    }
}

struct RecordingShutdown {
    log: Log,
    failure: Mutex<Option<ShutdownStep>>,
    langfuse: Langfuse,
}

impl ShutdownSteps for RecordingShutdown {
    fn run(&self, step: ShutdownStep) -> BoxFuture<'_, Result<(), StepError>> {
        self.log.push(&format!("step {step:?}"));
        let failure = *self.failure.lock().unwrap();
        Box::pin(async move {
            if failure == Some(step) {
                Err(StepError::new(
                    "shutdown step",
                    io::Error::other("step failed"),
                ))
            } else {
                Ok(())
            }
        })
    }

    fn flush_langfuse(&self) -> BoxFuture<'_, Result<Option<bool>, StepError>> {
        self.log.push("flush_langfuse");
        let outcome = self.langfuse;
        Box::pin(async move {
            match outcome {
                Langfuse::Absent => Ok(None),
                Langfuse::Flushed => Ok(Some(true)),
                Langfuse::Incomplete => Ok(Some(false)),
                Langfuse::Failed => Err(StepError::new(
                    "langfuse",
                    io::Error::other("export channel closed"),
                )),
            }
        })
    }
}

struct FakeServe {
    log: Log,
    outcome: Answer,
}

impl ProxyServe for FakeServe {
    fn run<'a>(
        &'a self,
        config: Config,
        environment: &'a BTreeMap<String, String>,
        host: &'a str,
        port: u16,
    ) -> BoxFuture<'a, Result<(), ServeError>> {
        let models = config.model_list.len();
        let azure = environment.get("AZURE_API_VERSION");
        self.log.push(&format!(
            "serve {host}:{port} models={models} azure={azure:?}"
        ));
        let outcome = self.outcome;
        Box::pin(async move {
            if outcome.is_yes() {
                Ok(())
            } else {
                Err(ServeError::Random)
            }
        })
    }
}

struct FakeHooks {
    log: Log,
    fails: Answer,
}

impl StartupHooks for FakeHooks {
    fn run<'a>(&'a self, specs: &'a [String]) -> BoxFuture<'a, Result<(), StartupHookError>> {
        let joined = specs.join("|");
        self.log.push(&format!("startup_hooks {joined}"));
        let fails = self.fails;
        Box::pin(async move {
            if fails.is_yes() {
                Err(StartupHookError::Python {
                    source: HooksError::InterpreterMissing,
                })
            } else {
                Ok(())
            }
        })
    }
}

struct FakeFilter {
    log: Log,
}

impl SemanticFilterStartup for FakeFilter {
    fn run<'a>(
        &'a self,
        block: Option<&'a ConfigValue>,
        _router: Option<&'a Arc<dyn SemanticFilterRuntime>>,
    ) -> BoxFuture<'a, ()> {
        let enabled = filter::enabled(block);
        self.log.push(&format!("semantic_filter enabled={enabled}"));
        Box::pin(async {})
    }
}

struct Harness {
    log: Log,
    startup: RecordingStartup,
    shutdown: RecordingShutdown,
    serve: FakeServe,
    hooks: Option<FakeHooks>,
    filter: Option<FakeFilter>,
    config: Config,
    environment: BTreeMap<String, String>,
    output: OutputBuffer,
}

impl Harness {
    fn new(source: &str) -> Self {
        let log = Log::default();
        Self {
            startup: RecordingStartup::new(&log),
            shutdown: RecordingShutdown {
                log: log.clone(),
                failure: Mutex::new(None),
                langfuse: Langfuse::Absent,
            },
            serve: FakeServe {
                log: log.clone(),
                outcome: Answer::Yes,
            },
            log,
            hooks: None,
            filter: None,
            config: load_config(source),
            environment: BTreeMap::new(),
            output: OutputBuffer::default(),
        }
    }

    async fn run(self) -> Outcome {
        let handle = self.output.clone();
        let startup: Arc<dyn StartupSteps> = Arc::new(self.startup);
        let shutdown: Arc<dyn ShutdownSteps> = Arc::new(self.shutdown);
        let serve: Arc<dyn ProxyServe> = Arc::new(self.serve);
        let startup_hooks = self
            .hooks
            .map(|hooks| -> Arc<dyn StartupHooks> { Arc::new(hooks) });
        let semantic_filter = self
            .filter
            .map(|filter| -> Arc<dyn SemanticFilterStartup> { Arc::new(filter) });
        let output: Box<dyn Write + Send> = Box::new(self.output);
        let inputs = LifespanInputs {
            config: self.config,
            environment: self.environment,
            cli: CliValues::default(),
            host: "127.0.0.1".to_owned(),
            port: 4000,
            output,
            python_hooks: Arc::new(PythonHooks::new(None)),
            startup_hooks,
            semantic_filter,
            semantic_filter_router: None,
            stored_secret_counter: None,
            startup,
            shutdown,
            serve,
        };
        let result = run_proxy(inputs).await;
        Outcome {
            result,
            entries: self.log.entries(),
            output: handle.text(),
        }
    }
}

struct Outcome {
    result: Result<(), LifespanError>,
    entries: Vec<String>,
    output: String,
}

fn base_harness() -> Harness {
    Harness::new(BASE_CONFIG)
}

fn no_database_harness() -> Harness {
    base_harness()
}

fn database_harness() -> Harness {
    let mut harness = base_harness();
    harness.startup.database = Answer::Yes;
    harness.startup.model_info = Answer::Yes;
    harness
        .environment
        .insert("DATABASE_URL".to_owned(), "postgres://example".to_owned());
    harness
}

#[tokio::test]
async fn startup_hook_specs_are_trimmed_and_blank_entries_skipped() {
    let mut harness = base_harness();
    harness.environment.insert(
        "LITELLM_WORKER_STARTUP_HOOKS".to_owned(),
        " pkg.mod:first , , ".to_owned(),
    );
    let log = harness.log.clone();
    harness.hooks = Some(FakeHooks {
        log,
        fails: Answer::No,
    });
    let outcome = harness.run().await;
    assert!(called(&outcome, "startup_hooks pkg.mod:first"));
    assert_eq!(position(&outcome.entries, "apply_verbose_levels None"), 0);
    assert_eq!(position(&outcome.entries, "startup_hooks pkg.mod:first"), 1);
    outcome.result.unwrap();
}

#[tokio::test]
async fn a_missing_or_failing_startup_hook_port_stops_startup() {
    let mut missing = base_harness();
    missing.environment.insert(
        "LITELLM_WORKER_STARTUP_HOOKS".to_owned(),
        "pkg.mod:first".to_owned(),
    );
    let error = missing.run().await.result.unwrap_err();
    assert!(matches!(&error, LifespanError::StartupHooksNeedPython));
    assert!(error.to_string().contains("LITELLM_WORKER_STARTUP_HOOKS"));
    let mut failing = base_harness();
    failing.environment.insert(
        "LITELLM_WORKER_STARTUP_HOOKS".to_owned(),
        "pkg.mod:first".to_owned(),
    );
    let log = failing.log.clone();
    failing.hooks = Some(FakeHooks {
        log,
        fails: Answer::Yes,
    });
    let error = failing.run().await.result.unwrap_err();
    assert!(matches!(&error, LifespanError::StartupHook(_)));
    assert!(error.to_string().contains("worker startup hook failed"));
}

#[tokio::test]
async fn a_disabled_or_non_bool_semantic_filter_block_is_skipped() {
    let mut disabled = base_harness();
    disabled.config = filter_config(false);
    let skipped = disabled.run().await;
    assert!(
        !skipped
            .entries
            .iter()
            .any(|entry| entry.starts_with("semantic_filter"))
    );
    skipped.result.unwrap();
    let mut text = base_harness();
    text.config = filter_block(
        load_config(BASE_CONFIG),
        ConfigValue::Text("true".to_owned()),
    );
    let skipped_text = text.run().await;
    assert!(
        !skipped_text
            .entries
            .iter()
            .any(|entry| entry.starts_with("semantic_filter"))
    );
    skipped_text.result.unwrap();
}

#[tokio::test]
async fn semantic_filter_runs_before_jwt_with_a_port() {
    let mut harness = base_harness();
    harness.config = filter_config(true);
    let log = harness.log.clone();
    harness.filter = Some(FakeFilter { log });
    let outcome = harness.run().await;
    let entries = &outcome.entries;
    assert!(
        position(entries, "select_usage_redis") < position(entries, "semantic_filter enabled=true")
    );
    assert!(
        position(entries, "semantic_filter enabled=true")
            < position(entries, "jwt_auth memory=60.0 redis=None")
    );
    outcome.result.unwrap();
}

#[tokio::test]
async fn an_enabled_semantic_filter_without_a_port_is_not_built() {
    let mut harness = base_harness();
    harness.config = filter_config(true);
    let error = harness.run().await.result.unwrap_err();
    assert!(matches!(
        &error,
        LifespanError::NotBuilt { feature } if *feature == "mcp_semantic_tool_filter"
    ));
}

#[tokio::test]
async fn usage_redis_supplies_the_transaction_buffer() {
    let mut harness = no_database_harness();
    harness.startup.usage_redis = Answer::Yes;
    harness.startup.buffer_flag = Some(BoolOrText::Bool(true));
    let outcome = harness.run().await;
    assert!(!called(&outcome, "build_buffer_redis"));
    outcome.result.unwrap();
}

#[tokio::test]
async fn buffer_redis_is_built_only_when_the_flag_is_on() {
    let mut on = no_database_harness();
    on.startup.buffer_flag = Some(BoolOrText::Bool(true));
    on.startup.buffer_redis = Answer::Yes;
    let built = on.run().await;
    assert!(called(&built, "build_buffer_redis"));
    built.result.unwrap();
    let mut off = no_database_harness();
    off.startup.buffer_flag = Some(BoolOrText::Bool(false));
    let skipped = off.run().await;
    assert!(!called(&skipped, "build_buffer_redis"));
    skipped.result.unwrap();
}

#[tokio::test]
async fn a_requested_buffer_redis_that_is_not_built_stops_startup() {
    let mut harness = no_database_harness();
    harness.startup.buffer_flag = Some(BoolOrText::Bool(true));
    harness.startup.buffer_redis = Answer::No;
    let error = harness.run().await.result.unwrap_err();
    assert!(matches!(&error, LifespanError::StartupCheck(_)));
    assert!(error.to_string().contains("use_redis_transaction_buffer"));
}

#[tokio::test]
async fn auth_cache_ttl_override_sets_memory_and_redis() {
    let outcome = Harness::new(TTL_CONFIG).run().await;
    assert!(called(&outcome, "jwt_auth memory=30.0 redis=Some(30.0)"));
    outcome.result.unwrap();
}

#[tokio::test]
async fn a_failed_password_migration_is_logged_and_startup_continues() {
    let (logs, _guard) = capture_logs();
    let mut harness = database_harness();
    *harness.startup.password_error.lock().unwrap() = Some("no accounts table");
    let outcome = harness.run().await;
    assert!(called(&outcome, "serve 127.0.0.1:4000 models=0 azure=None"));
    assert!(
        logs.contents()
            .contains("Password migration skipped: password_migration failed: no accounts table")
    );
    outcome.result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn agent_grant_migration_retries_three_times_and_stops_when_clean() {
    let (logs, _guard) = capture_logs();
    let mut harness = database_harness();
    harness.startup.grants.lock().unwrap().extend([
        GrantAnswer::Rows(AgentGrantMigration {
            rewritten: 2,
            missed: 1,
        }),
        GrantAnswer::Failed,
        GrantAnswer::Rows(AgentGrantMigration {
            rewritten: 0,
            missed: 0,
        }),
        GrantAnswer::Rows(AgentGrantMigration {
            rewritten: 0,
            missed: 9,
        }),
    ]);
    let outcome = harness.run().await;
    let calls = outcome
        .entries
        .iter()
        .filter(|entry| entry.as_str() == "agent_grant_migration")
        .count();
    assert_eq!(calls, 3);
    let contents = logs.contents();
    assert!(contents.contains("Rewrote 2 object_permission rows from legacy config agent ids"));
    assert!(contents.contains("attempt 1/3 left 1 rows unmigrated"));
    assert!(
        contents.contains("attempt 2/3 failed: agent_grant_migration failed: registry unavailable")
    );
    outcome.result.unwrap();
}

#[tokio::test]
async fn a_prometheus_directory_that_cannot_be_listed_is_logged() {
    let (logs, _guard) = capture_logs();
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut harness = base_harness();
    harness.environment.insert(
        "PROMETHEUS_MULTIPROC_DIR".to_owned(),
        file.path().to_str().unwrap().to_owned(),
    );
    let outcome = harness.run().await;
    assert!(
        logs.contents()
            .contains("Failed to clean the Prometheus multiprocess folder")
    );
    outcome.result.unwrap();
}

#[tokio::test]
async fn the_prometheus_directory_reaches_mark_worker_exit() {
    let (logs, _guard) = capture_logs();
    let directory = tempfile::tempdir().unwrap();
    let mut harness = base_harness();
    harness.environment.insert(
        "PROMETHEUS_MULTIPROC_DIR".to_owned(),
        directory.path().to_str().unwrap().to_owned(),
    );
    let outcome = harness.run().await;
    assert!(logs.contents().contains("marked worker"));
    outcome.result.unwrap();
}
