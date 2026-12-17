use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_guardrails::prompt_injection::error::PromptInjectionError;
use betterlite_guardrails::prompt_injection::hook::{HookCallType, InjectionJudge};
use betterlite_models::billing_text::FormattedPromptData;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_server_management::python_hooks::PythonHooks;
use secrecy::ExposeSecret as _;
use serde_json::Number;
use tokio::task::yield_now;

use super::doubles::{AttachLog, recording_targets, test_shutdown};
use super::startup_cases::judge_detector;
use super::support::{
    OkTuning, buffer_enabled_config, config_with_general, detached_startup, empty_resources,
    environment_map, execute_sql, job_inputs, load_config, provision, refused_port,
    refused_redis_environment, reporter, secret_lookup, set_general_settings,
};
use crate::background_jobs::PROXY_WORKER_HEARTBEAT_JOB_ID;
use crate::job_scheduler::{BoxFuture, SchedulerState};
use crate::lifespan::LifespanInputs;
use crate::lifespan::error::LifespanError;
use crate::lifespan::ports::{
    Env, ProxyServe, ServeAddress, ServeError, ShutdownSteps, StartupSteps,
};
use crate::lifespan::production::ProductionStartup;
use crate::lifespan::shutdown::{self as shutdown_lifespan, ShutdownInputs};
use crate::lifespan::startup::{self as startup_lifespan, Started};
use crate::startup_checks::database_steps::OpenDatabase;

const SQL_INSERT_UI_SETTINGS: &str = r#"INSERT INTO "LiteLLM_UISettings" (id, ui_settings, updated_at) VALUES ('ui_settings', $1::text::jsonb, now())"#;

struct NoServe;

impl ProxyServe for NoServe {
    fn run<'serve>(
        &'serve self,
        _config: Config,
        _environment: &'serve BTreeMap<String, String>,
        _address: ServeAddress<'serve>,
        _python_hooks: Arc<PythonHooks>,
    ) -> BoxFuture<'serve, Result<(), ServeError>> {
        Box::pin(async { Ok(()) })
    }
}

fn base_config() -> Config {
    load_config(
        "general_settings:\n  master_key: sk-test\n  disable_model_info_refresh: true\nlitellm_settings:\n  default_redis_ttl: 120\n",
        &[("DEFAULT_REDIS_MAJOR_VERSION", "6")],
    )
}

fn set_general_values(config: &mut Config, fields: &[(&str, ConfigValue)]) {
    let mut general = ConfigObject::new();
    for (key, value) in fields {
        general.insert((*key).to_owned(), value.clone());
    }
    config_with_general(config, general);
}

fn configured_redis(port: u16) -> ConfigValue {
    let block = ConfigObject::from([
        ("host".to_owned(), ConfigValue::Text("127.0.0.1".to_owned())),
        (
            "port".to_owned(),
            ConfigValue::Number(Number::from(i64::from(port))),
        ),
    ]);
    ConfigValue::Object(block)
}

fn install_targets(startup: &ProductionStartup) -> AttachLog {
    let (targets, log) = recording_targets();
    let mut resources = empty_resources();
    resources.cache_targets = Some(targets);
    startup.install_resources(resources);
    log
}

pub(super) fn lifespan_inputs(
    config: Config,
    environment: Env,
    startup: Arc<ProductionStartup>,
) -> LifespanInputs {
    let startup_steps: Arc<dyn StartupSteps> = startup;
    let shutdown_steps: Arc<dyn ShutdownSteps> = Arc::new(test_shutdown());
    let output: Box<dyn Write + Send + Sync> = Box::new(Vec::<u8>::new());
    let stderr: Box<dyn Write + Send + Sync> = Box::new(Vec::<u8>::new());
    let serve: Arc<dyn ProxyServe> = Arc::new(NoServe);
    LifespanInputs {
        config,
        environment,
        host: "127.0.0.1".to_owned(),
        port: 4000,
        output,
        stderr,
        python_hooks: Arc::new(PythonHooks::new(None)),
        startup_hooks: None,
        semantic_filter: None,
        semantic_filter_router: None,
        stored_secret_counter: None,
        startup: startup_steps,
        shutdown: shutdown_steps,
        serve,
    }
}

pub(super) async fn run_shutdown(inputs: &LifespanInputs, started: Started) {
    shutdown_lifespan::run(
        ShutdownInputs {
            steps: inputs.shutdown.as_ref(),
            python_hooks: inputs.python_hooks.as_ref(),
        },
        started,
    )
    .await
    .unwrap();
}

fn startup_database_environment(fixture: &PostgresFixture) -> Env {
    environment_map(&[
        ("DATABASE_URL", fixture.options.url.expose_secret()),
        ("DISABLE_PRISMA_HEALTH_CHECK_ON_STARTUP", "true"),
    ])
}

async fn open_seeded_database(env: &Env) -> OpenDatabase {
    let startup = detached_startup();
    let config = load_config("", &[]);
    let lookup = secret_lookup();
    startup
        .database_setup(&config, env, &lookup, reporter())
        .await
        .unwrap()
        .expect("the database opens")
}

async fn close_database(opened: OpenDatabase) {
    let OpenDatabase {
        running,
        handle,
        lifecycle,
        ..
    } = opened;
    lifecycle.stop().await;
    running.shutdown().await;
    drop(handle);
    yield_now().await;
}

fn assert_redis_endpoint(cache: &RedisCache, port: u16) {
    assert_eq!(cache.transport.family, RedisCacheFamily::Standalone);
    assert_eq!(cache.transport.settings.host.as_deref(), Some("127.0.0.1"));
    assert_eq!(cache.transport.settings.port, Some(i64::from(port)));
    assert_eq!(cache.default_ttl, 120);
    assert_eq!(cache.redis_major_version, 6);
}

#[tokio::test]
async fn lifespan_attaches_a_configured_coordination_redis() {
    let port = refused_port().address.port();
    let startup = Arc::new(detached_startup());
    let log = install_targets(&startup);
    let mut config = base_config();
    set_general_values(
        &mut config,
        &[
            ("use_redis_transaction_buffer", ConfigValue::Bool(true)),
            ("coordination_redis", configured_redis(port)),
        ],
    );
    let mut inputs = lifespan_inputs(config, environment_map(&[]), Arc::clone(&startup));
    let started = startup_lifespan::run(&mut inputs).await.unwrap();
    let usage = started
        .usage_redis
        .as_ref()
        .expect("the configured Redis is selected");
    assert_redis_endpoint(usage, port);
    let buffer = started
        .buffer_redis
        .as_ref()
        .expect("the buffer borrows the usage Redis");
    assert!(Arc::ptr_eq(usage, buffer));
    assert_eq!(
        log.entries(),
        vec![
            String::from("spend_counter"),
            String::from("cli_sso"),
            String::from("config"),
        ]
    );
    let live = startup.live_general_settings();
    assert_eq!(
        live.get("disable_model_info_refresh"),
        Some(&JsonValue::Bool(true))
    );
    run_shutdown(&inputs, started).await;
}

#[tokio::test]
async fn lifespan_builds_an_environment_transaction_buffer() {
    let port = refused_port().address.port();
    let startup = Arc::new(detached_startup());
    let log = install_targets(&startup);
    let mut config = base_config();
    set_general_values(
        &mut config,
        &[("use_redis_transaction_buffer", ConfigValue::Bool(true))],
    );
    let env = refused_redis_environment(port);
    let mut inputs = lifespan_inputs(config, env, Arc::clone(&startup));
    let started = startup_lifespan::run(&mut inputs).await.unwrap();
    assert!(started.usage_redis.is_none());
    let buffer = started
        .buffer_redis
        .as_ref()
        .expect("the flag builds a buffer from REDIS_*");
    assert_redis_endpoint(buffer, port);
    assert!(log.entries().is_empty());
    run_shutdown(&inputs, started).await;
}

#[tokio::test]
async fn lifespan_borrows_the_previous_usage_redis_for_transaction_buffer() {
    let port = refused_port().address.port();
    let startup = Arc::new(detached_startup());
    let previous = startup
        .build_buffer_redis(
            None,
            &buffer_enabled_config(),
            &refused_redis_environment(port),
        )
        .await
        .unwrap()
        .expect("the buffer client builds");
    let (targets, log) = recording_targets();
    let mut resources = empty_resources();
    resources.cache_targets = Some(targets);
    resources.cache_usage = Some(Arc::clone(&previous));
    startup.install_resources(resources);
    let mut config = base_config();
    set_general_values(
        &mut config,
        &[("use_redis_transaction_buffer", ConfigValue::Bool(true))],
    );
    let mut inputs = lifespan_inputs(config, environment_map(&[]), Arc::clone(&startup));
    let started = startup_lifespan::run(&mut inputs).await.unwrap();
    let usage = started
        .usage_redis
        .as_ref()
        .expect("the previous usage Redis is kept");
    assert!(Arc::ptr_eq(usage, &previous));
    let buffer = started
        .buffer_redis
        .as_ref()
        .expect("the buffer borrows the kept usage Redis");
    assert!(Arc::ptr_eq(buffer, &previous));
    assert_redis_endpoint(usage, port);
    assert_eq!(
        log.entries(),
        vec![
            String::from("spend_counter"),
            String::from("cli_sso"),
            String::from("config"),
        ]
    );
    run_shutdown(&inputs, started).await;
}

#[tokio::test]
async fn lifespan_attaches_a_persisted_coordination_redis() {
    let fixture = provision().await;
    let env = startup_database_environment(&fixture);
    let opened = open_seeded_database(&env).await;
    let port = refused_port().address.port();
    let row = format!(r#"{{"coordination_redis":{{"host":"127.0.0.1","port":{port}}}}}"#);
    set_general_settings(&opened.handle.store, &row).await;
    close_database(opened).await;
    let startup = Arc::new(detached_startup());
    let log = install_targets(&startup);
    let mut config = base_config();
    set_general_values(
        &mut config,
        &[("use_redis_transaction_buffer", ConfigValue::Bool(true))],
    );
    let mut inputs = lifespan_inputs(config, env, Arc::clone(&startup));
    let started = startup_lifespan::run(&mut inputs).await.unwrap();
    let usage = started
        .usage_redis
        .as_ref()
        .expect("the persisted Redis is selected");
    assert_redis_endpoint(usage, port);
    let buffer = started
        .buffer_redis
        .as_ref()
        .expect("the buffer borrows the usage Redis");
    assert!(Arc::ptr_eq(usage, buffer));
    assert_eq!(
        log.entries(),
        vec![
            String::from("spend_counter"),
            String::from("cli_sso"),
            String::from("config"),
        ]
    );
    run_shutdown(&inputs, started).await;
    yield_now().await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn lifespan_resolves_the_refresh_flag_before_scheduling() {
    let pairs = [("DISABLE_REFRESH", "true")];
    let config = load_config(
        "general_settings:\n  master_key: sk-test\n  disable_model_info_refresh: os.environ/DISABLE_REFRESH\n",
        &pairs,
    );
    let startup = Arc::new(detached_startup());
    let mut inputs = lifespan_inputs(config, environment_map(&pairs), Arc::clone(&startup));
    let started = startup_lifespan::run(&mut inputs).await.unwrap();
    assert!(started.model_info.is_none());
    assert_eq!(
        startup
            .live_general_settings()
            .get("disable_model_info_refresh"),
        Some(&JsonValue::Bool(true))
    );
    run_shutdown(&inputs, started).await;
}

#[tokio::test]
async fn readiness_details_from_the_startup_environment_override_persisted_false() {
    let fixture = provision().await;
    let mut env = startup_database_environment(&fixture);
    env.extend(environment_map(&[("DETAILS", "true")]));
    let opened = open_seeded_database(&env).await;
    let payload = r#"{"allow_public_health_readiness_details": false}"#;
    execute_sql(&opened.handle.store, SQL_INSERT_UI_SETTINGS, &[&payload]).await;
    close_database(opened).await;
    let config = load_config(
        "general_settings:\n  master_key: sk-test\n  disable_model_info_refresh: true\n  allow_public_health_readiness_details: os.environ/DETAILS\n",
        &[],
    );
    let startup = Arc::new(detached_startup());
    let mut inputs = lifespan_inputs(config, env, Arc::clone(&startup));
    let started = startup_lifespan::run(&mut inputs).await.unwrap();
    let live = startup.live_general_settings();
    let key = "allow_public_health_readiness_details";
    assert!(live.shadows_db_value(key));
    assert_eq!(live.get(key), Some(&JsonValue::Bool(true)));
    assert!(inputs.config.sections.health_readiness.allow_public_details);
    run_shutdown(&inputs, started).await;
    yield_now().await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn missing_readiness_flag_keeps_details_private_without_a_database() {
    let config = load_config(
        "general_settings:\n  master_key: sk-test\n  disable_model_info_refresh: true\n  allow_public_health_readiness_details: os.environ/DETAILS\n",
        &[],
    );
    let startup = Arc::new(detached_startup());
    let mut inputs = lifespan_inputs(config, environment_map(&[]), Arc::clone(&startup));
    let started = startup_lifespan::run(&mut inputs).await.unwrap();
    let live = startup.live_general_settings();
    assert_eq!(
        live.get("allow_public_health_readiness_details"),
        Some(&JsonValue::Bool(false))
    );
    run_shutdown(&inputs, started).await;
}

#[tokio::test]
async fn invalid_readiness_environment_flag_stops_startup() {
    let config = load_config(
        "general_settings:\n  master_key: sk-test\n  allow_public_health_readiness_details: os.environ/DETAILS\n",
        &[],
    );
    let env = environment_map(&[("DETAILS", "invalid")]);
    let mut inputs = lifespan_inputs(config, env, Arc::new(detached_startup()));
    let error = startup_lifespan::run(&mut inputs)
        .await
        .err()
        .expect("an invalid boolean must fail startup");
    assert!(matches!(error, LifespanError::Environment(_)));
    assert_eq!(
        error.to_string(),
        "environment variable DETAILS must be a bool"
    );
}

#[tokio::test]
async fn environment_backed_yaml_flags_override_persisted_ui_values() {
    let fixture = provision().await;
    let env = startup_database_environment(&fixture);
    let opened = open_seeded_database(&env).await;
    let payload = r#"{"forward_llm_provider_auth_headers": true, "disable_key_generate_for_org_admin": false}"#;
    execute_sql(&opened.handle.store, SQL_INSERT_UI_SETTINGS, &[&payload]).await;
    let config = load_config(
        "general_settings:\n  forward_llm_provider_auth_headers: os.environ/FORWARD_AUTH\n  disable_key_generate_for_org_admin: os.environ/DISABLE_KEYS\n",
        &[("FORWARD_AUTH", "false"), ("DISABLE_KEYS", "true")],
    );
    let startup = detached_startup();
    let settings = startup.ui_settings(&opened.handle, &config).await.unwrap();
    let live = startup.live_general_settings();
    assert!(settings.shadows_db_value("forward_llm_provider_auth_headers"));
    assert!(settings.shadows_db_value("disable_key_generate_for_org_admin"));
    assert_eq!(
        live.get("forward_llm_provider_auth_headers"),
        Some(&JsonValue::Bool(false))
    );
    assert_eq!(
        live.get("disable_key_generate_for_org_admin"),
        Some(&JsonValue::Bool(true))
    );
    close_database(opened).await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn lifespan_retains_persisted_ui_settings_for_serving() {
    let fixture = provision().await;
    let env = startup_database_environment(&fixture);
    let opened = open_seeded_database(&env).await;
    let payload = r#"{"forward_client_headers_to_llm_api": true, "forward_llm_provider_auth_headers": true, "disable_key_generate_for_org_admin": false, "disable_custom_api_keys": false}"#;
    execute_sql(&opened.handle.store, SQL_INSERT_UI_SETTINGS, &[&payload]).await;
    close_database(opened).await;
    let startup = Arc::new(detached_startup());
    let config = load_config(
        "general_settings:\n  master_key: sk-test\n  disable_model_info_refresh: true\n  forward_llm_provider_auth_headers: false\n  disable_key_generate_for_org_admin: true\n  disable_custom_api_keys: true\n",
        &[],
    );
    let mut inputs = lifespan_inputs(config, env, Arc::clone(&startup));
    let started = startup_lifespan::run(&mut inputs).await.unwrap();
    let live = startup.live_general_settings();
    assert_eq!(
        live.get("forward_client_headers_to_llm_api"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(
        live.get("forward_llm_provider_auth_headers"),
        Some(&JsonValue::Bool(false))
    );
    assert_eq!(
        live.get("disable_key_generate_for_org_admin"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(
        live.get("disable_custom_api_keys"),
        Some(&JsonValue::Bool(true))
    );
    assert!(live.get("master_key").is_none());
    run_shutdown(&inputs, started).await;
    yield_now().await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn lifespan_registers_supplied_background_jobs_and_retains_the_scheduler() {
    let fixture = provision().await;
    let mut env = startup_database_environment(&fixture);
    let timeouts = environment_map(&[
        ("SCHEDULED_JOB_SHUTDOWN_FINISH_TIMEOUT_SECONDS", "0"),
        ("SCHEDULED_JOB_SHUTDOWN_CANCEL_TIMEOUT_SECONDS", "0"),
    ]);
    env.extend(timeouts.clone());
    let startup = Arc::new(detached_startup());
    let mut resources = empty_resources();
    resources.background_jobs = Some(job_inputs(Arc::new(OkTuning)));
    startup.install_resources(resources);
    let mut inputs = lifespan_inputs(base_config(), env, Arc::clone(&startup));
    let started = startup_lifespan::run(&mut inputs).await.unwrap();
    assert_eq!(started.environment, timeouts);
    let scheduler = started
        .scheduler
        .as_ref()
        .expect("the runner retains the registered scheduler");
    assert_eq!(scheduler.state(), SchedulerState::Running);
    assert!(scheduler.get_job(PROXY_WORKER_HEARTBEAT_JOB_ID).is_some());
    run_shutdown(&inputs, started).await;
    yield_now().await;
    fixture.close_async().await.unwrap();
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct JudgeCall {
    model: String,
    system_prompt: String,
    user_prompt: String,
}

#[derive(Default)]
struct RecordingJudge {
    calls: Mutex<Vec<JudgeCall>>,
}

impl RecordingJudge {
    fn calls(&self) -> Vec<JudgeCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl InjectionJudge for RecordingJudge {
    async fn complete(
        &self,
        model: &str,
        system_prompt: &str,
        user_prompt: &str,
    ) -> Result<Option<String>, PromptInjectionError> {
        self.calls.lock().unwrap().push(JudgeCall {
            model: model.to_owned(),
            system_prompt: system_prompt.to_owned(),
            user_prompt: user_prompt.to_owned(),
        });
        Ok(Some("UNSAFE".to_owned()))
    }
}

fn user_messages() -> Vec<Json> {
    let mut message = JsonObject::new();
    message.insert("role".to_owned(), Json::Text("user".to_owned()));
    message.insert("content".to_owned(), Json::Text("hello".to_owned()));
    vec![Json::Object(message)]
}

#[tokio::test]
async fn lifespan_updates_the_shared_prompt_detector_for_serving() {
    let startup = Arc::new(detached_startup());
    startup
        .register_prompt_detector(judge_detector())
        .await
        .unwrap();
    assert!(startup.prompt_detectors().await.entries.is_empty());
    let config = load_config(
        "model_list:\n  - model_name: judge\n    litellm_params:\n      model: openai/gpt-4o\ngeneral_settings:\n  master_key: sk-test\n  disable_model_info_refresh: true\nlitellm_settings:\n  prompt_injection_params:\n    llm_api_check: true\n    llm_api_name: judge\n    llm_api_system_prompt: system\n    llm_api_fail_call_string: UNSAFE\n",
        &[],
    );
    let mut inputs = lifespan_inputs(config, environment_map(&[]), Arc::clone(&startup));
    let started = startup_lifespan::run(&mut inputs).await.unwrap();
    assert!(startup.live_general_settings().get("master_key").is_none());
    let judge = RecordingJudge::default();
    let prompt = user_messages();
    let request = FormattedPromptData {
        messages: Some(prompt.as_slice()),
        prompt: None,
        input: None,
    };
    let detectors = startup.prompt_detectors().await;
    let detector = detectors
        .entries
        .first()
        .expect("the registered detector is retained");
    let outcome = detector
        .moderation(&judge, HookCallType::Completion, &request)
        .await;
    let rejection = outcome.expect_err("the unsafe judge verdict rejects the prompt");
    assert!(matches!(rejection, PromptInjectionError::Rejected));
    let calls = judge.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].model, "judge");
    assert_eq!(calls[0].system_prompt, "system");
    assert_eq!(calls[0].user_prompt, "hello");
    run_shutdown(&inputs, started).await;
}
