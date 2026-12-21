#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error as _;
use std::fs;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::auth_cache::Settings as AuthCacheSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::proxy_logging::state::installed_semantic_filter;
use betterlite_server_management::proxy_request_contracts::coordination_redis::BoolOrText;
use betterlite_server_management::python_hooks::{HooksError, PythonHooks};
use betterlite_server_ops::hooks::mcp_semantic_filter::{
    SemanticFilterError, SemanticFilterRuntime, SemanticToolFilterSettings, SemanticToolIndex,
};
use betterlite_server_ops::hooks::semantic_filter_proxy::SemanticFilterSlot;
use betterlite_server_ops::hooks::semantic_filter_proxy::startup::BlockSources;
use secrecy::ExposeSecret as _;
use tokio::time::Instant;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::MakeWriter;

use crate::config_boot::test_support::{managed_state, secret_lookup};
use crate::job_scheduler::BoxFuture;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::error::{LifespanError, StepError};
use crate::lifespan::feedback;
use crate::lifespan::ports::{
    AgentGrantMigration, ProxyServe, ServeAddress, ServeApp, ServeError, ShutdownSteps,
    StartupSteps,
};
use crate::lifespan::shutdown::{self, ShutdownInputs};
use crate::lifespan::startup::{self, filter, migrations};
use crate::lifespan::{
    LifespanInputs, SemanticFilterBoot, SemanticFilterStartup, StartupHookError, StartupHooks,
    run_proxy,
};

mod config_source_cases;
mod failure_alerts;
mod fakes;
pub(super) mod handoff_support;
mod initialize_cases;
mod lifecycle_cases;
mod support;

use fakes::{RecordingShutdown, RecordingStartup};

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

    fn require(self, step: &'static str, message: &'static str) -> Result<(), StepError> {
        if self.is_yes() {
            return Ok(());
        }
        Err(StepError::new(step, io::Error::other(message)))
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
        buffer_text(&self.0)
    }
}

fn buffer_text(buffer: &Arc<Mutex<Vec<u8>>>) -> String {
    let bytes = buffer
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    String::from_utf8(bytes).unwrap()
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
        buffer_text(&self.0)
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
    fs::write(&path, text).unwrap();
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

pub(super) fn position(entries: &[String], entry: &str) -> usize {
    entries
        .iter()
        .position(|item| item.as_str() == entry)
        .unwrap()
}

fn assert_entries(outcome: &Outcome, expected: &[&str]) {
    let actual: Vec<&str> = outcome.entries.iter().map(String::as_str).collect();
    assert_eq!(actual.as_slice(), expected);
}

struct FakeServe {
    log: Log,
    outcome: Answer,
}

impl ProxyServe for FakeServe {
    fn run<'serve>(
        &'serve self,
        app: ServeApp,
        environment: &'serve BTreeMap<String, String>,
        address: ServeAddress<'serve>,
    ) -> BoxFuture<'serve, Result<(), ServeError>> {
        let models = app.config.model_list.len();
        let azure = environment.get("AZURE_API_VERSION");
        let ServeAddress { host, port } = address;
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
    fn run<'hooks>(
        &'hooks self,
        specs: &'hooks [String],
    ) -> BoxFuture<'hooks, Result<(), StartupHookError>> {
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
    fn run<'filter>(
        &'filter self,
        block: Option<&'filter ConfigValue>,
        _router: Option<&'filter Arc<dyn SemanticFilterRuntime>>,
    ) -> BoxFuture<'filter, ()> {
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
    stderr: OutputBuffer,
}

async fn finish_run(
    recording: &RecordingStartup,
    mut result: Result<(), LifespanError>,
) -> Result<(), LifespanError> {
    if let Err(error) = recording.close_fixtures().await {
        match &result {
            Ok(()) => result = Err(LifespanError::Step(error)),
            Err(primary) => tracing::error!(
                "cleaning up the test database fixture failed after {primary}: {error}"
            ),
        }
    }
    result
}

impl Harness {
    fn new(source: &str) -> Self {
        let log = Log::default();
        let shutdown = RecordingShutdown {
            log: log.clone(),
            failure: Mutex::new(None),
            langfuse: Langfuse::Absent,
        };
        Self {
            startup: RecordingStartup::new(&log),
            shutdown,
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
            stderr: OutputBuffer::default(),
        }
    }

    fn prepare(self) -> Prepared {
        let (output, stderr) = (self.output.clone(), self.stderr.clone());
        let recording = Arc::new(self.startup);
        let shared = Arc::clone(&recording);
        let startup: Arc<dyn StartupSteps> = shared;
        let shutdown: Arc<dyn ShutdownSteps> = Arc::new(self.shutdown);
        let serve: Arc<dyn ProxyServe> = Arc::new(self.serve);
        let startup_hooks = self
            .hooks
            .map(|hooks| -> Arc<dyn StartupHooks> { Arc::new(hooks) });
        let semantic_filter = self
            .filter
            .map(|filter| -> Arc<dyn SemanticFilterStartup> { Arc::new(filter) });
        let writer: Box<dyn Write + Send + Sync> = Box::new(self.output);
        let errors: Box<dyn Write + Send + Sync> = Box::new(self.stderr);
        let inputs = LifespanInputs {
            config: self.config,
            loaded_config_path: None,
            environment: self.environment,
            host: "127.0.0.1".to_owned(),
            port: 4000,
            output: writer,
            stderr: errors,
            python_hooks: Arc::new(PythonHooks::new(None)),
            startup_hooks,
            semantic_filter,
            semantic_filter_router: None,
            stored_secret_counter: None,
            startup,
            shutdown,
            serve,
        };
        Prepared {
            inputs,
            recording,
            log: self.log,
            output,
            stderr,
        }
    }

    async fn run(self) -> Outcome {
        let prepared = self.prepare();
        let proxied = Box::pin(run_proxy(prepared.inputs)).await;
        let finished = finish_run(&prepared.recording, proxied).await;
        Outcome {
            result: finished,
            entries: prepared.log.entries(),
            output: prepared.output.text(),
            stderr: prepared.stderr.text(),
        }
    }
}

struct Prepared {
    inputs: LifespanInputs,
    recording: Arc<RecordingStartup>,
    log: Log,
    output: OutputBuffer,
    stderr: OutputBuffer,
}

struct Outcome {
    result: Result<(), LifespanError>,
    entries: Vec<String>,
    output: String,
    stderr: String,
}

fn base_harness() -> Harness {
    Harness::new(BASE_CONFIG)
}

// run_proxy over the recording steps and the given server, answering the pointers start recorded
pub(super) async fn run_with_serve(serve: Arc<dyn ProxyServe>) -> Vec<String> {
    let mut prepared = base_harness().prepare();
    prepared.inputs.serve = serve;
    let proxied = Box::pin(run_proxy(prepared.inputs)).await;
    finish_run(&prepared.recording, proxied).await.unwrap();
    prepared.recording.pointers.entries()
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
    let hook_error = failing.run().await.result.unwrap_err();
    assert!(matches!(&hook_error, LifespanError::StartupHook(_)));
    let hook_message = hook_error.to_string();
    assert!(hook_message.contains("worker startup hook failed"));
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

// records the embedding model of each index build and refuses it, so no embedder is needed
#[derive(Default)]
struct RecordingRuntime(Mutex<Vec<String>>);

#[async_trait]
impl SemanticFilterRuntime for RecordingRuntime {
    async fn build_index(
        &self,
        settings: &SemanticToolFilterSettings,
    ) -> Result<Arc<dyn SemanticToolIndex>, SemanticFilterError> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(settings.embedding_model.clone());
        Err(SemanticFilterError::Failed(
            "no index in this test".to_owned(),
        ))
    }

    async fn expand_mcp_tools(
        &self,
        tools: &[JsonValue],
        _user_api_key_dict: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonValue>, SemanticFilterError> {
        Ok(tools.to_vec())
    }

    async fn served_mcp_names(&self, names: BTreeSet<String>) -> BTreeSet<String> {
        names
    }
}

fn reference_config(enabled: &str) -> Config {
    let mut block = ConfigObject::new();
    block.insert("enabled".to_owned(), ConfigValue::Text(enabled.to_owned()));
    let model = ConfigValue::Text("os.environ/EMBED_MODEL".to_owned());
    block.insert("embedding_model".to_owned(), model);
    filter_block(load_config(BASE_CONFIG), ConfigValue::Object(block))
}

#[tokio::test]
async fn an_enabled_environment_reference_reaches_the_port_and_other_text_does_not() {
    let mut referenced = base_harness();
    referenced.config = reference_config("os.environ/FILTER_ON");
    let referenced_log = referenced.log.clone();
    referenced.filter = Some(FakeFilter {
        log: referenced_log,
    });
    let reached = referenced.run().await;
    assert!(called(&reached, "semantic_filter enabled=true"));
    reached.result.unwrap();
    let mut plain = base_harness();
    plain.config = reference_config("yes");
    let plain_log = plain.log.clone();
    plain.filter = Some(FakeFilter { log: plain_log });
    let skipped = plain.run().await;
    let entries = &skipped.entries;
    assert!(
        !entries
            .iter()
            .any(|entry| entry.starts_with("semantic_filter"))
    );
    skipped.result.unwrap();
}

#[tokio::test]
async fn the_boot_port_hands_its_slot_to_proxy_logging_and_reads_the_environment() {
    let mut harness = base_harness();
    harness.config = reference_config("os.environ/FILTER_ON");
    harness.environment = BTreeMap::from([
        ("FILTER_ON".to_owned(), "true".to_owned()),
        ("EMBED_MODEL".to_owned(), "embed-env".to_owned()),
    ]);
    let mut prepared = harness.prepare();
    let initial = Arc::new(SecretLookup::environment_only());
    let sources = BlockSources {
        secrets: Arc::clone(&initial),
        environment: BTreeMap::new(),
    };
    let boot = Arc::new(SemanticFilterBoot {
        slot: Arc::new(SemanticFilterSlot::default()),
        sources: RwLock::new(sources),
    });
    let port: Arc<dyn SemanticFilterStartup> = Arc::<SemanticFilterBoot>::clone(&boot);
    prepared.inputs.semantic_filter = Some(port);
    let runtime = Arc::new(RecordingRuntime::default());
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<RecordingRuntime>::clone(&runtime);
    prepared.inputs.semantic_filter_router = Some(router);
    let booted = startup::start(&mut prepared.inputs).await.unwrap();
    let installed = installed_semantic_filter(&booted.started.proxy_logging);
    assert!(installed.is_some_and(|slot| Arc::ptr_eq(slot, &boot.slot)));
    let built = runtime.0.lock().unwrap().clone();
    assert_eq!(built, ["embed-env"]);
    let handed = boot.sources.read().unwrap().clone();
    assert!(!Arc::ptr_eq(&handed.secrets, &initial));
    let model = handed.environment.get("EMBED_MODEL").map(String::as_str);
    assert_eq!(model, Some("embed-env"));
    finish_run(&prepared.recording, Ok(())).await.unwrap();
}

#[tokio::test]
async fn a_port_without_a_slot_leaves_proxy_logging_without_one() {
    let mut harness = base_harness();
    harness.config = filter_config(true);
    let log = harness.log.clone();
    harness.filter = Some(FakeFilter { log });
    let mut prepared = harness.prepare();
    let booted = startup::start(&mut prepared.inputs).await.unwrap();
    assert!(installed_semantic_filter(&booted.started.proxy_logging).is_none());
    finish_run(&prepared.recording, Ok(())).await.unwrap();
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
    let harness = database_harness();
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
    let log = Log::default();
    let startup = RecordingStartup::new(&log);
    startup.grants.lock().unwrap().extend([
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
    migrations::run(&startup, &support::empty_handle(), support::no_agents()).await;
    let calls = log
        .entries()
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
    let refused = outcome.result.err();
    assert!(matches!(refused, Some(LifespanError::Multiprocess { .. })));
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

#[test]
fn feedback_box_prints_a_centered_litellm_message() {
    const MESSAGES: [&str; 8] = [
        "'The thing I wish you improved is...'",
        "'A feature I really want is...'",
        "'The worst thing about this product is...'",
        "'This product would be better if...'",
        "'I don't like how this works...'",
        "'It would help me if you could add...'",
        "'This feature doesn't meet my needs because...'",
        "'I get frustrated when the product...'",
    ];
    let message_line = format!("# {}{}{} #", " ".repeat(28), "abc", " ".repeat(28));
    assert!(feedback::box_text("abc").contains(&message_line));
    let mut output = OutputBuffer::default();
    output
        .write_all(feedback::box_text(feedback::chosen_message()).as_bytes())
        .unwrap();
    let text = output.text();
    assert!(MESSAGES.iter().any(|message| text.contains(*message)));
}

#[tokio::test]
async fn worker_config_debug_flags_plan_the_verbose_levels() {
    let mut harness = base_harness();
    harness
        .environment
        .insert("WORKER_CONFIG".to_owned(), r#"{"debug": true}"#.to_owned());
    let outcome = harness.run().await;
    let entries = &outcome.entries;
    assert_eq!(
        entries.first().map(String::as_str),
        Some("apply_verbose_levels Some(Info)")
    );
    assert_eq!(
        entries.get(1).map(String::as_str),
        Some("apply_verbose_levels Some(Info)")
    );
    outcome.result.unwrap();
}

#[test]
fn the_gateway_cache_carries_the_default_ttls() {
    let settings = AuthCacheSettings::default();
    let cache = GatewayAuthCache::build(&settings).unwrap();
    assert_eq!(cache.memory_ttl.to_bits(), 60.0_f64.to_bits());
    assert_eq!(cache.redis_ttl, None);
}

#[tokio::test]
async fn an_empty_prometheus_directory_is_ignored() {
    let (logs, _guard) = capture_logs();
    let mut harness = base_harness();
    harness
        .environment
        .insert("PROMETHEUS_MULTIPROC_DIR".to_owned(), String::new());
    let outcome = harness.run().await;
    let contents = logs.contents();
    assert!(!contents.contains("Failed to clean the Prometheus multiprocess folder"));
    assert!(!contents.contains("marked worker"));
    outcome.result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn agent_grant_migration_waits_five_seconds_between_attempts() {
    let log = Log::default();
    let startup = RecordingStartup::new(&log);
    startup.grants.lock().unwrap().extend([
        GrantAnswer::Rows(AgentGrantMigration {
            rewritten: 0,
            missed: 1,
        }),
        GrantAnswer::Rows(AgentGrantMigration {
            rewritten: 0,
            missed: 1,
        }),
        GrantAnswer::Rows(AgentGrantMigration {
            rewritten: 0,
            missed: 1,
        }),
    ]);
    let started = Instant::now();
    migrations::run(&startup, &support::empty_handle(), support::no_agents()).await;
    assert_eq!(started.elapsed(), Duration::from_secs(10));
}

#[tokio::test]
async fn agent_grant_migration_stops_after_a_clean_first_attempt() {
    let (logs, _guard) = capture_logs();
    let harness = database_harness();
    harness
        .startup
        .grants
        .lock()
        .unwrap()
        .push_back(GrantAnswer::Rows(AgentGrantMigration {
            rewritten: 0,
            missed: 0,
        }));
    let outcome = harness.run().await;
    let calls = outcome
        .entries
        .iter()
        .filter(|entry| entry.as_str() == "agent_grant_migration")
        .count();
    assert_eq!(calls, 1);
    assert!(!logs.contents().contains("Rewrote 0 object_permission rows"));
    outcome.result.unwrap();
}

#[tokio::test]
async fn a_missing_master_key_refuses_startup_with_the_fix_printed() {
    let outcome = Harness::new("model_list: []\n").run().await;
    assert!(outcome.stderr.contains("betterlite refused to start"));
    assert!(
        outcome
            .stderr
            .contains("Neither general_settings.master_key nor the LITELLM_MASTER_KEY")
    );
    assert!(!called(&outcome, "step Migrations"));
    let error = outcome.result.unwrap_err();
    assert!(matches!(&error, LifespanError::MasterKey(_)));
}

#[tokio::test]
async fn the_master_key_can_come_from_the_environment() {
    let mut harness = Harness::new("model_list: []\n");
    harness
        .environment
        .insert("LITELLM_MASTER_KEY".to_owned(), "sk-env-key".to_owned());
    let outcome = harness.run().await;
    assert!(called(&outcome, "serve 127.0.0.1:4000 models=0 azure=None"));
    outcome.result.unwrap();
}

#[tokio::test]
async fn a_boolean_master_key_environment_value_counts_as_unset() {
    let mut harness = Harness::new("model_list: []\n");
    harness
        .environment
        .insert("LITELLM_MASTER_KEY".to_owned(), "true".to_owned());
    let outcome = harness.run().await;
    assert!(outcome.stderr.contains(
        "Neither general_settings.master_key nor the LITELLM_MASTER_KEY environment variable is set."
    ));
    let error = outcome.result.unwrap_err();
    assert!(matches!(&error, LifespanError::MasterKey(_)));
}

#[tokio::test]
async fn the_override_environment_flag_allows_an_unset_master_key() {
    let (logs, _guard) = capture_logs();
    let mut harness = Harness::new("model_list: []\n");
    harness.environment.insert(
        "LITELLM_DANGEROUSLY_PERMIT_WEAK_OR_UNSET_MASTER_KEY".to_owned(),
        "true".to_owned(),
    );
    let outcome = harness.run().await;
    assert!(
        logs.contents()
            .contains("Never run this outside local development")
    );
    outcome.result.unwrap();
}

#[tokio::test]
async fn the_override_setting_allows_an_unset_master_key() {
    let (logs, _guard) = capture_logs();
    let mut harness = Harness::new("model_list: []\n");
    harness.config.document.general_settings.insert(
        "dangerously_permit_weak_or_unset_master_key".to_owned(),
        ConfigValue::Bool(true),
    );
    let outcome = harness.run().await;
    assert!(
        logs.contents()
            .contains("Never run this outside local development")
    );
    outcome.result.unwrap();
}

#[tokio::test]
async fn config_file_path_errors_keep_the_config_text_out_of_the_error_and_logs() {
    let secret = "sk-config-secret-must-not-be-logged";
    let directory = tempfile::tempdir().unwrap();
    let source = format!("general_settings:\n  master_key: {secret}\n  broken: [\n");
    let path = write_file(&directory, "broken.yaml", &source);
    let (logs, _guard) = capture_logs();
    let mut harness = base_harness();
    harness
        .environment
        .insert("CONFIG_FILE_PATH".to_owned(), path.clone());
    let outcome = harness.run().await;
    let error = outcome
        .result
        .expect_err("the malformed config stops startup");
    let mut chain = error.to_string();
    let mut cause = error.source();
    while let Some(inner) = cause {
        chain.push_str(&inner.to_string());
        cause = inner.source();
    }
    assert!(chain.contains(&path), "{chain}");
    assert!(!chain.contains(secret), "{chain}");
    let contents = logs.contents();
    assert!(
        contents.contains("failed to read or resolve configuration"),
        "{contents}"
    );
    assert!(!contents.contains(secret), "{contents}");
    assert!(!outcome.stderr.contains(secret), "{}", outcome.stderr);
}

#[tokio::test]
async fn startup_reuses_the_load_lookup() {
    let directory = tempfile::tempdir().unwrap();
    let path = write_file(
        &directory,
        "managed.yaml",
        "general_settings:\n  master_key: os.environ/LOAD_LOOKUP_SECRET\n",
    );
    let mut prepared = base_harness().prepare();
    prepared
        .inputs
        .environment
        .insert("CONFIG_FILE_PATH".to_owned(), path);
    let lookup = Arc::new(secret_lookup(Some(managed_state(Some("sk-managed")))));
    let started = startup::start_with_secrets(&mut prepared.inputs, Arc::clone(&lookup))
        .await
        .unwrap()
        .started;
    assert!(Arc::ptr_eq(&started.secrets, &lookup));
    assert_eq!(
        prepared
            .inputs
            .config
            .general_settings
            .master_key
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned()),
        Some("sk-managed".to_owned())
    );
    assert!(
        !prepared
            .inputs
            .environment
            .contains_key("LOAD_LOOKUP_SECRET")
    );
    let inputs = ShutdownInputs {
        steps: prepared.inputs.shutdown.as_ref(),
        python_hooks: prepared.inputs.python_hooks.as_ref(),
    };
    let stopped = shutdown::stop(inputs, started).await;
    finish_run(&prepared.recording, stopped).await.unwrap();
}
