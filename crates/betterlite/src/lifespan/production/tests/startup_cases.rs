use std::str::FromStr as _;
use std::sync::Arc;

use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_auth::jwt_claims::settings::JwtAuthSettings;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_server_management::proxy_request_contracts::coordination_redis::BoolOrText;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use tracing::Level;
use tracing::subscriber::set_default;
use tracing_subscriber::Registry;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::registry;
use tracing_subscriber::reload;

use super::support::{
    FailingTuning, OkTuning, background_health_check_config, buffer_default_config,
    buffer_disabled_config, buffer_enabled_config, capture_logs, config_with_general,
    config_with_litellm, detached_startup, empty_handle, environment_map, job_inputs, load_config,
    no_agents, refused_port, refused_redis_environment, reporter, secret_lookup,
};
use crate::background_jobs::{
    MODEL_INFO_REFRESH_JOB_ID, ModelInfoRefresh, PROXY_WORKER_HEARTBEAT_JOB_ID,
};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::SchedulerState;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::initialize::{CliGeneralConfig, CliModelConfig, CliModelParams};
use crate::lifespan::ports::{Env, ShutdownSteps as _, StartupSteps as _};
use crate::lifespan::production::{ProductionShutdown, ProductionStartup};
use crate::verbose_levels::{LevelPlan, LogLevel};

const JWT_CONFIG: &str = "general_settings:\n  litellm_jwtauth:\n    user_id_jwt_field: os.environ/USER_ID_FIELD\n    user_email_jwt_field: plain@example.com\n    user_id_upsert: true\n    org_id_jwt_field: org\n    issuers:\n      - issuer: https://idp.example.com\n        jwks_url: os.environ/JWKS_URL\n        disable_audience_validation: true\n";

fn cli_model_config(model: Option<&str>) -> CliModelConfig {
    CliModelConfig {
        model: model.map(str::to_owned),
        params: CliModelParams {
            alias: None,
            api_base: None,
            headers: None,
            max_tokens: None,
            temperature: None,
            request_timeout: None,
        },
        general: CliGeneralConfig {
            drop_params: false,
            add_function_to_prompt: false,
            max_budget: None,
        },
    }
}

fn config_with_general_document(config: &mut Config, fields: ConfigObject) {
    config.document.general_settings = fields;
}

fn budget_config() -> Config {
    load_config("litellm_settings:\n  max_budget: 10\n", &[])
}

fn config_with_duration(config: &mut Config, value: ConfigValue) {
    let litellm = ConfigObject::from([("budget_duration".to_owned(), value)]);
    config_with_litellm(config, litellm);
}

#[tokio::test]
async fn apply_verbose_levels_sets_requested_targets_and_ignores_without_layer() {
    let (layer, handle): (
        reload::Layer<Targets, Registry>,
        reload::Handle<Targets, Registry>,
    ) = reload::Layer::new(Targets::new());
    let subscriber = registry().with(layer);
    let guard = set_default(subscriber);
    let startup = ProductionStartup::new(handle.clone());
    startup.apply_verbose_levels(LevelPlan {
        package: Some(LogLevel::Info),
        router: Some(LogLevel::Debug),
        proxy: None,
    });
    let targets = handle.clone_current().unwrap();
    assert!(targets.would_enable("LiteLLM", &Level::INFO));
    assert!(!targets.would_enable("LiteLLM", &Level::DEBUG));
    assert!(targets.would_enable("LiteLLM Router", &Level::DEBUG));
    assert!(!targets.would_enable("LiteLLM Proxy", &Level::INFO));
    drop(guard);
    startup.apply_verbose_levels(LevelPlan {
        package: Some(LogLevel::Debug),
        router: Some(LogLevel::Info),
        proxy: Some(LogLevel::Debug),
    });
    assert!(handle.clone_current().is_none());
}

#[tokio::test]
async fn coordination_settings_reads_the_document() {
    let startup = detached_startup();
    let empty = load_config("", &[]);
    let defaults = startup.coordination_settings(&empty).unwrap();
    assert!(defaults.coordination_redis.is_none());
    assert!(defaults.use_redis_transaction_buffer.is_none());
    let mut config = load_config("", &[]);
    config_with_general(
        &mut config,
        ConfigObject::from([(
            "use_redis_transaction_buffer".to_owned(),
            ConfigValue::Bool(true),
        )]),
    );
    let settings = startup.coordination_settings(&config).unwrap();
    assert!(matches!(
        settings.use_redis_transaction_buffer,
        Some(BoolOrText::Bool(true))
    ));
    let mut malformed = load_config("", &[]);
    config_with_litellm(
        &mut malformed,
        ConfigObject::from([(
            "enable_redis_auth_cache".to_owned(),
            ConfigValue::Text("yes".to_owned()),
        )]),
    );
    let error = startup
        .coordination_settings(&malformed)
        .err()
        .expect("the document fails to deserialize");
    assert_eq!(error.step, "coordination_settings");
    assert!(
        error
            .to_string()
            .contains("the coordination Redis selection failed")
    );
}

#[tokio::test]
async fn max_budget_reads_the_section() {
    let startup = detached_startup();
    assert_eq!(startup.max_budget(&load_config("", &[])), Decimal::ZERO);
    let config = load_config("litellm_settings:\n  max_budget: 12.5\n", &[]);
    assert_eq!(
        startup.max_budget(&config),
        Decimal::from_str("12.5").unwrap()
    );
}

#[tokio::test]
async fn database_setup_without_url_caches_master_key_and_tolerates_flag() {
    let startup = detached_startup();
    let config = load_config("", &[]);
    let env = environment_map(&[
        ("LITELLM_MASTER_KEY", "sk-env-key"),
        ("DISABLE_PRISMA_HEALTH_CHECK_ON_STARTUP", "not-a-bool"),
    ]);
    let lookup = secret_lookup();
    let opened = startup
        .database_setup(&config, &env, &lookup, reporter())
        .await
        .unwrap();
    assert!(opened.is_none());
    assert_eq!(
        startup.cached_master_key(&config).unwrap().expose_secret(),
        "sk-env-key"
    );
    let configured = load_config("general_settings:\n  master_key: sk-config-key\n", &[]);
    let opened = startup
        .database_setup(&configured, &env, &lookup, reporter())
        .await
        .unwrap();
    assert!(opened.is_none());
    assert_eq!(
        startup
            .cached_master_key(&configured)
            .unwrap()
            .expose_secret(),
        "sk-config-key"
    );
    let cleared = startup
        .database_setup(&config, &environment_map(&[]), &lookup, reporter())
        .await
        .unwrap();
    assert!(cleared.is_none());
    assert!(startup.cached_master_key(&config).is_none());
}

#[tokio::test]
async fn database_setup_reports_an_unresolvable_secret_reference() {
    let startup = detached_startup();
    let mut config = load_config("", &[]);
    config_with_general_document(
        &mut config,
        ConfigObject::from([("placeholder".to_owned(), ConfigValue::Bool(true))]),
    );
    let env = environment_map(&[("LITELLM_MASTER_KEY", "os.environ/oidc/secret")]);
    let lookup = secret_lookup();
    let error = startup
        .database_setup(&config, &env, &lookup, reporter())
        .await
        .err()
        .expect("the OIDC reference cannot be resolved");
    assert_eq!(error.step, "database_setup");
}

#[tokio::test]
async fn migrations_are_skipped_without_a_database() {
    let startup = detached_startup();
    let handle = empty_handle();
    let empty = load_config("", &[]);
    startup.migrations(&handle, &empty).await.unwrap();
    let previous_only = load_config("", &[("LITELLM_MIGRATE_FROM_MASTER_KEY", "sk-previous")]);
    startup.migrations(&handle, &previous_only).await.unwrap();
    let master_only = load_config("general_settings:\n  master_key: sk-current\n", &[]);
    startup.migrations(&handle, &master_only).await.unwrap();
    let salted = load_config(
        "general_settings:\n  master_key: sk-current\n",
        &[
            ("LITELLM_MIGRATE_FROM_MASTER_KEY", "sk-previous"),
            ("LITELLM_SALT_KEY", "salt"),
        ],
    );
    startup.migrations(&handle, &salted).await.unwrap();
    let same_key = load_config(
        "general_settings:\n  master_key: sk-same\n",
        &[("LITELLM_MIGRATE_FROM_MASTER_KEY", "sk-same")],
    );
    startup.migrations(&handle, &same_key).await.unwrap();
    let rotating = load_config(
        "general_settings:\n  master_key: sk-current\n",
        &[("LITELLM_MIGRATE_FROM_MASTER_KEY", "sk-previous")],
    );
    let error = startup
        .migrations(&handle, &rotating)
        .await
        .err()
        .expect("a rotation needs a database session");
    assert_eq!(error.step, "migrations");
}

#[tokio::test]
async fn migrations_use_the_cached_master_key_first() {
    let startup = detached_startup();
    let handle = empty_handle();
    let empty = load_config("", &[]);
    let env = environment_map(&[("LITELLM_MASTER_KEY", "sk-previous")]);
    let lookup = secret_lookup();
    let opened = startup
        .database_setup(&empty, &env, &lookup, reporter())
        .await
        .unwrap();
    assert!(opened.is_none());
    let rotating = load_config(
        "general_settings:\n  master_key: sk-other\n",
        &[("LITELLM_MIGRATE_FROM_MASTER_KEY", "sk-previous")],
    );
    startup.migrations(&handle, &rotating).await.unwrap();
}

#[tokio::test]
async fn password_migration_and_agent_grant_errors_without_a_database() {
    let startup = detached_startup();
    let handle = empty_handle();
    let error = startup
        .password_migration(&handle)
        .await
        .err()
        .expect("password migration needs a database");
    assert_eq!(error.step, "password_migration");
    let empty_registry = no_agents();
    let unchanged = startup
        .agent_grant_migration(&handle, empty_registry)
        .await
        .unwrap();
    assert_eq!(unchanged.rewritten, 0);
    assert_eq!(unchanged.missed, 0);
    let entry: Json =
        serde_json::from_str(r#"{"agent_name":"alpha","agent_card_params":{"model":"gpt-4o"}}"#)
            .unwrap();
    let registry = AgentRegistry::default();
    registry.load_agents_from_config(Some(&[entry])).unwrap();
    let error = startup
        .agent_grant_migration(&handle, Arc::new(registry))
        .await
        .err()
        .expect("agent grants need a database");
    assert_eq!(error.step, "agent_grant_migration");
}

#[tokio::test]
async fn the_usage_redis_is_none_without_redis_config() {
    let startup = detached_startup();
    let empty = load_config("", &[]);
    let env = environment_map(&[]);
    let lookup = secret_lookup();
    assert!(
        startup
            .select_usage_redis(None, &empty, &env, &lookup)
            .await
            .unwrap()
            .is_none()
    );
    let mut malformed = load_config("", &[]);
    config_with_litellm(
        &mut malformed,
        ConfigObject::from([(
            "enable_redis_auth_cache".to_owned(),
            ConfigValue::Text("yes".to_owned()),
        )]),
    );
    assert!(
        startup
            .select_usage_redis(None, &malformed, &env, &lookup)
            .await
            .unwrap()
            .is_none()
    );
    let handle = empty_handle();
    assert!(
        startup
            .select_usage_redis(Some(&handle), &empty, &env, &lookup)
            .await
            .unwrap()
            .is_none()
    );
}

async fn build_buffer_redis_reuses_and_skips(
    startup: &ProductionStartup,
    built: &Arc<RedisCache>,
    enabled: &Config,
    env: &Env,
) {
    let malformed_env = environment_map(&[("REDIS_CLUSTER_NODES", "not json")]);
    let shared_buffer = startup
        .build_buffer_redis(Some(built), enabled, &malformed_env)
        .await
        .unwrap()
        .expect("the usage cache is reused");
    assert!(Arc::ptr_eq(&shared_buffer, built));
    let disabled = startup
        .build_buffer_redis(None, &buffer_disabled_config(), env)
        .await
        .unwrap();
    assert!(disabled.is_none());
    let defaulted = startup
        .build_buffer_redis(None, &buffer_default_config(), env)
        .await
        .unwrap();
    assert!(defaulted.is_none());
    let no_target = startup
        .build_buffer_redis(None, enabled, &environment_map(&[]))
        .await
        .unwrap();
    assert!(no_target.is_none());
}

async fn build_buffer_redis_rejects_malformed_input(
    startup: &ProductionStartup,
    enabled: &Config,
    env: &Env,
) {
    let mut malformed = buffer_disabled_config();
    config_with_litellm(
        &mut malformed,
        ConfigObject::from([(
            "enable_redis_auth_cache".to_owned(),
            ConfigValue::Text("yes".to_owned()),
        )]),
    );
    let error = startup
        .build_buffer_redis(None, &malformed, env)
        .await
        .err()
        .expect("the malformed document is rejected");
    assert_eq!(error.step, "build_buffer_redis");
    let malformed_env = environment_map(&[("REDIS_CLUSTER_NODES", "not json")]);
    let error = startup
        .build_buffer_redis(None, enabled, &malformed_env)
        .await
        .err()
        .expect("the malformed node list is rejected");
    assert_eq!(error.step, "build_buffer_redis");
}

#[tokio::test]
async fn build_buffer_redis_uses_a_usage_cache_and_reads_the_flag() {
    let startup = detached_startup();
    let refused = refused_port();
    let port = refused.address.port();
    let env = refused_redis_environment(port);
    let enabled = buffer_enabled_config();
    let built = startup
        .build_buffer_redis(None, &enabled, &env)
        .await
        .unwrap()
        .expect("the enabled flag builds a buffer client");
    assert_eq!(built.default_ttl, 120);
    assert_eq!(built.transport.settings.port, Some(i64::from(port)));
    build_buffer_redis_reuses_and_skips(&startup, &built, &enabled, &env).await;
    build_buffer_redis_rejects_malformed_input(&startup, &enabled, &env).await;
}

#[tokio::test]
async fn jwt_auth_builds_the_handler_from_settings() {
    let startup = detached_startup();
    let config = load_config(JWT_CONFIG, &[("USER_ID_FIELD", "sub")]);
    let built = GatewayAuthCache::build(&config.sections.auth_cache).unwrap();
    let cache = Arc::new(built);
    let handler = startup
        .jwt_auth(&cache, &config, no_agents())
        .await
        .unwrap();
    assert_eq!(handler.settings.user_id_jwt_field.as_deref(), Some("sub"));
    assert_eq!(
        handler.settings.user_email_jwt_field.as_deref(),
        Some("plain@example.com")
    );
    assert!(handler.settings.user_id_upsert);
    assert_eq!(handler.settings.org_id_jwt_field.as_deref(), Some("org"));
    assert_eq!(
        handler.trusted_issuers,
        vec!["https://idp.example.com".to_owned()]
    );
    assert_eq!(handler.leeway, 0);
    assert!(handler.agent_lookup.is_some());
    let empty = load_config("", &[]);
    let defaults = startup.jwt_auth(&cache, &empty, no_agents()).await.unwrap();
    assert_eq!(defaults.settings, JwtAuthSettings::default());
    assert!(defaults.trusted_issuers.is_empty());
    assert!(defaults.agent_lookup.is_some());
}

#[tokio::test]
async fn install_cli_model_refuses_the_quick_start() {
    let startup = detached_startup();
    startup
        .install_cli_model(&cli_model_config(None))
        .await
        .unwrap();
    let error = startup
        .install_cli_model(&cli_model_config(Some("gpt-4o")))
        .await
        .err()
        .expect("the quick start is refused");
    assert_eq!(error.step, "install_cli_model");
    assert!(
        error
            .to_string()
            .contains("the --model quick start is not supported yet")
    );
}

#[tokio::test]
async fn prompt_injection_validates_the_judge_model() {
    let startup = detached_startup();
    let empty = load_config("", &[]);
    startup.prompt_injection(&empty).await.unwrap();
    let params = "litellm_settings:\n  prompt_injection_params:\n    llm_api_check: true\n    llm_api_name: judge\n    llm_api_system_prompt: system\n    llm_api_fail_call_string: UNSAFE\n";
    let valid = load_config(
        &format!(
            "model_list:\n  - model_name: judge\n    litellm_params:\n      model: openai/gpt-4o\n{params}"
        ),
        &[],
    );
    startup.prompt_injection(&valid).await.unwrap();
    let missing = load_config(params, &[]);
    let error = startup
        .prompt_injection(&missing)
        .await
        .err()
        .expect("the judge model must be listed");
    assert_eq!(error.step, "prompt_injection");
    let wrong = load_config(
        &format!(
            "model_list:\n  - model_name: other\n    litellm_params:\n      model: openai/gpt-4o\n{params}"
        ),
        &[],
    );
    let error = startup
        .prompt_injection(&wrong)
        .await
        .err()
        .expect("the judge model must match a listed model_name");
    assert_eq!(error.step, "prompt_injection");
}

async fn proxy_budget_rejects_malformed_fields(
    startup: &ProductionStartup,
    handle: &DatabaseHandle,
) {
    let mut non_text = budget_config();
    config_with_duration(&mut non_text, ConfigValue::Bool(true));
    let error = startup
        .proxy_budget(handle, &non_text)
        .await
        .err()
        .expect("a non-text duration is rejected");
    assert_eq!(error.step, "proxy_budget");
    let mut non_object = budget_config();
    drop(non_object.document.values.insert(
        "litellm_settings".to_owned(),
        ConfigValue::Text("bad".to_owned()),
    ));
    let error = startup
        .proxy_budget(handle, &non_object)
        .await
        .err()
        .expect("a non-object litellm_settings has no duration");
    assert_eq!(error.step, "proxy_budget");
}

#[tokio::test]
async fn proxy_budget_reports_a_missing_budget_duration() {
    let startup = detached_startup();
    let handle = empty_handle();
    let zero = load_config("", &[]);
    startup.proxy_budget(&handle, &zero).await.unwrap();
    assert!(startup.tasks.is_empty());
    let mut missing = budget_config();
    let error = startup
        .proxy_budget(&handle, &missing)
        .await
        .err()
        .expect("a max_budget needs a duration");
    assert_eq!(error.step, "proxy_budget");
    assert!(error.to_string().contains("budget_duration"));
    drop(missing.document.values.remove("litellm_settings"));
    let error = startup
        .proxy_budget(&handle, &missing)
        .await
        .err()
        .expect("a missing litellm_settings block has no duration");
    assert_eq!(error.step, "proxy_budget");
    proxy_budget_rejects_malformed_fields(&startup, &handle).await;
}

#[tokio::test]
async fn proxy_budget_with_duration_spawns_the_background_upsert() {
    let startup = detached_startup();
    let handle = empty_handle();
    let mut config = budget_config();
    config_with_duration(&mut config, ConfigValue::Text("30d".to_owned()));
    let (logs, guard) = capture_logs();
    startup.proxy_budget(&handle, &config).await.unwrap();
    assert!(!startup.tasks.is_empty());
    startup.tasks.close();
    startup.tasks.wait().await;
    drop(guard);
    assert!(
        logs.contents()
            .contains("Failed to upsert the proxy budget row:")
    );
}

#[tokio::test]
async fn warm_spend_skips_zero_and_logs_failures_in_background() {
    let startup = detached_startup();
    let handle = empty_handle();
    startup
        .warm_spend(&handle, &load_config("", &[]))
        .await
        .unwrap();
    assert!(startup.tasks.is_empty());
    let config = budget_config();
    let (logs, guard) = capture_logs();
    startup.warm_spend(&handle, &config).await.unwrap();
    assert!(!startup.tasks.is_empty());
    startup.tasks.close();
    startup.tasks.wait().await;
    drop(guard);
    assert!(
        logs.contents()
            .contains("Global spend cache warm-up at startup skipped or failed:")
    );
}

async fn default_team_budgets_requires_a_master_key(
    startup: &ProductionStartup,
    handle: &DatabaseHandle,
) {
    startup
        .default_team_budgets(handle, &load_config("", &[]))
        .await
        .unwrap();
    let without_teams = load_config(
        "litellm_settings:\n  default_internal_user_params:\n    user_role: internal_user\n",
        &[],
    );
    startup
        .default_team_budgets(handle, &without_teams)
        .await
        .unwrap();
    let teams = load_config(
        "litellm_settings:\n  default_internal_user_params:\n    teams: []\n",
        &[],
    );
    let error = startup
        .default_team_budgets(handle, &teams)
        .await
        .err()
        .expect("teams need a master key");
    assert_eq!(error.step, "default_team_budgets");
    assert!(
        error
            .to_string()
            .contains("master_key is required to update default team budgets")
    );
}

async fn default_team_budgets_accepts_valid_and_cached_settings(
    startup: &ProductionStartup,
    handle: &DatabaseHandle,
) {
    let configured = load_config(
        "general_settings:\n  master_key: sk-test\nlitellm_settings:\n  default_internal_user_params:\n    teams: []\n",
        &[],
    );
    startup
        .default_team_budgets(handle, &configured)
        .await
        .unwrap();
    let invalid = load_config(
        "general_settings:\n  master_key: sk-test\nlitellm_settings:\n  default_internal_user_params:\n    teams:\n      a: b\n",
        &[],
    );
    let error = startup
        .default_team_budgets(handle, &invalid)
        .await
        .err()
        .expect("teams must be a list");
    assert_eq!(error.step, "default_team_budgets");
    let cached = load_config(
        "litellm_settings:\n  default_internal_user_params:\n    teams: []\n",
        &[],
    );
    let env = environment_map(&[("LITELLM_MASTER_KEY", "sk-env")]);
    let lookup = secret_lookup();
    let opened = startup
        .database_setup(&load_config("", &[]), &env, &lookup, reporter())
        .await
        .unwrap();
    assert!(opened.is_none());
    startup.default_team_budgets(handle, &cached).await.unwrap();
}

#[tokio::test]
async fn default_team_budgets_checks_parameters_and_master_key() {
    let startup = detached_startup();
    let handle = empty_handle();
    default_team_budgets_requires_a_master_key(&startup, &handle).await;
    default_team_budgets_accepts_valid_and_cached_settings(&startup, &handle).await;
}

#[tokio::test]
async fn ui_settings_warns_without_a_database() {
    let startup = detached_startup();
    let handle = empty_handle();
    let (logs, guard) = capture_logs();
    startup
        .ui_settings(&handle, &load_config("", &[]))
        .await
        .unwrap();
    drop(guard);
    assert!(
        logs.contents()
            .contains("Could not refresh UI settings from the database")
    );
}

#[tokio::test]
async fn background_health_checks_spawns_only_when_enabled_with_a_database() {
    let startup = detached_startup();
    let handle = empty_handle();
    let disabled = load_config("", &[]);
    startup
        .background_health_checks(Some(&handle), &disabled)
        .await
        .unwrap();
    assert!(startup.tasks.is_empty());
    let enabled = background_health_check_config();
    startup
        .background_health_checks(None, &enabled)
        .await
        .unwrap();
    assert!(startup.tasks.is_empty());
    startup
        .background_health_checks(Some(&handle), &enabled)
        .await
        .unwrap();
    assert!(!startup.tasks.is_empty());
}

#[tokio::test]
async fn adaptive_router_flusher_and_roi_sync_are_no_ops() {
    let startup = detached_startup();
    startup.adaptive_router_flusher().await.unwrap();
    let handle = empty_handle();
    startup
        .roi_scheduled_sync(&handle, &load_config("", &[]))
        .await
        .unwrap();
    assert!(startup.start_tracing().await.unwrap().is_none());
}

async fn model_info_refresh_builds_or_disables(
    startup: &ProductionStartup,
    empty: &Config,
    env: &Env,
) {
    let refresh = startup.model_info_refresh(empty, env).await.unwrap();
    let ModelInfoRefresh::Private(scheduler) = refresh else {
        panic!("the default refresh owns a private scheduler");
    };
    assert_eq!(scheduler.state(), SchedulerState::Running);
    assert!(scheduler.get_job(MODEL_INFO_REFRESH_JOB_ID).is_some());
    let disabled = load_config(
        "general_settings:\n  disable_model_info_refresh: true\n",
        &[],
    );
    let refresh = startup.model_info_refresh(&disabled, env).await.unwrap();
    assert!(matches!(refresh, ModelInfoRefresh::Disabled));
}

async fn model_info_refresh_rejects_bad_settings(startup: &ProductionStartup, empty: &Config) {
    let env = environment_map(&[]);
    let mut malformed = load_config("", &[]);
    config_with_general_document(
        &mut malformed,
        ConfigObject::from([(
            "disable_model_info_refresh".to_owned(),
            ConfigValue::Text("yes".to_owned()),
        )]),
    );
    let error = startup
        .model_info_refresh(&malformed, &env)
        .await
        .err()
        .expect("a non-bool setting is rejected");
    assert_eq!(error.step, "model_info_refresh");
    let bad_env = environment_map(&[("APSCHEDULER_MAX_INSTANCES", "0")]);
    let error = startup
        .model_info_refresh(empty, &bad_env)
        .await
        .err()
        .expect("a zero max_instances is rejected");
    assert_eq!(error.step, "model_info_refresh");
}

#[tokio::test]
async fn model_info_refresh_returns_the_private_scheduler_or_disabled() {
    let startup = detached_startup();
    let env = environment_map(&[]);
    let empty = load_config("", &[]);
    model_info_refresh_builds_or_disables(&startup, &empty, &env).await;
    model_info_refresh_rejects_bad_settings(&startup, &empty).await;
    let tuned_env = environment_map(&[
        ("APSCHEDULER_COALESCE", "false"),
        ("APSCHEDULER_MISFIRE_GRACE_TIME", "120"),
        ("APSCHEDULER_MAX_INSTANCES", "2"),
    ]);
    startup
        .model_info_refresh(&empty, &tuned_env)
        .await
        .unwrap();
}

#[tokio::test]
async fn register_jobs_returns_the_scheduler_shutdown_later_pauses() {
    let startup = detached_startup();
    let jobs = startup
        .register_jobs(job_inputs(Arc::new(OkTuning)))
        .await
        .unwrap();
    let mut scheduler = jobs.scheduler;
    assert_eq!(scheduler.state(), SchedulerState::Running);
    assert!(scheduler.get_job(PROXY_WORKER_HEARTBEAT_JOB_ID).is_some());
    ProductionShutdown
        .pause_scheduled_jobs(Some(&mut scheduler))
        .await
        .unwrap();
    assert_eq!(scheduler.state(), SchedulerState::Paused);
    let env = environment_map(&[
        ("SCHEDULED_JOB_SHUTDOWN_FINISH_TIMEOUT_SECONDS", "0"),
        ("SCHEDULED_JOB_SHUTDOWN_CANCEL_TIMEOUT_SECONDS", "0"),
    ]);
    ProductionShutdown
        .stop_in_flight_jobs(Some(&mut scheduler), &env)
        .await
        .unwrap();
    assert_eq!(scheduler.state(), SchedulerState::Stopped);
}

#[tokio::test]
async fn register_jobs_reports_registration_errors() {
    let startup = detached_startup();
    let error = startup
        .register_jobs(job_inputs(Arc::new(FailingTuning)))
        .await
        .err()
        .expect("failing tuning rejects registration");
    assert_eq!(error.step, "register_jobs");
}
