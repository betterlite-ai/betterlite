use std::collections::BTreeMap;
use std::env::current_dir;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_config::sections::key_management_settings::Settings as KeyManagementSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::settings::settings_rules::UI_SETTINGS_FIELDS;
use betterlite_config::types::Config;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_secret_managers::custom_interface::{
    CustomParams, CustomSecretError, CustomSecretFuture, CustomSecretManager,
};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use betterlite_server::health_shared::results::HealthResultsCache;
use betterlite_server::health_status_routes::state::HealthResultsSource as _;
use betterlite_server::proxy_router::handle::RouterHandle;
use secrecy::SecretString;
use tokio::fs::{create_dir_all, write};
use tokio::task::yield_now;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use super::doubles::{StaticDeployments, deployment_spec, test_shutdown};
use super::support::{
    FailingTuning, OkTuning, background_health_check_config, close_opened,
    config_with_general_document, detached_startup, empty_handle, empty_resources, environment_map,
    job_inputs, load_config, noop_job, open_fixture, query_value, scheduler,
};
use crate::background_jobs::{
    MODEL_INFO_REFRESH_JOB_ID, ModelInfoRefresh, PROXY_WORKER_HEARTBEAT_JOB_ID,
};
use crate::config_boot::environment::env_overlay;
use crate::config_boot::secret_manager::select_secret_manager;
use crate::config_boot::test_support::{config_from_yaml, managed_state, secret_lookup};
use crate::job_scheduler::SchedulerState;
use crate::lifespan::ports::{Env, ModelInfoRefreshRequest, ShutdownSteps as _, StartupSteps as _};
use crate::lifespan::production::ProductionStartup;
use crate::lifespan::router_boot::tests::support::{
    BootEnv, MockVault, config_from, environment, run_without_cache,
};

async fn stop_health(startup: &ProductionStartup) {
    startup.health_cancel().cancel();
    assert!(startup.health_cancel().is_cancelled());
    let tasks = startup.tasks();
    tasks.close();
    tasks.wait().await;
}

async fn wait_for_unhealthy(results: &HealthResultsCache) {
    timeout(Duration::from_secs(10), async {
        loop {
            if results.snapshot().unhealthy_count == 1 {
                return;
            }
            yield_now().await;
        }
    })
    .await
    .expect("the health cycle publishes its results");
}

fn live_router_startup(model_id: &str) -> (ProductionStartup, Arc<HealthResultsCache>) {
    let source = format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: {model_id}\n"
    );
    let config = load_config(&source, &[]);
    let parts = RouterParts::from_config(&config, false);
    let router = ProxyRouter::build(parts).expect("the health router builds");
    let startup = detached_startup();
    let results = Arc::new(HealthResultsCache::default());
    let mut resources = empty_resources();
    resources.router = Some(Arc::new(RouterHandle::new(Some(router))));
    resources.health_results = Some(Arc::clone(&results));
    startup.install_resources(resources);
    (startup, results)
}

#[tokio::test]
async fn background_health_checks_spawn_only_when_enabled() {
    let startup = detached_startup();
    let handle = empty_handle();
    startup
        .background_health_checks(Some(&handle), &load_config("", &[]))
        .await
        .unwrap();
    assert!(startup.tasks().is_empty());
    let enabled = background_health_check_config();
    startup
        .background_health_checks(None, &enabled)
        .await
        .unwrap();
    assert!(!startup.tasks().is_empty());
    stop_health(&startup).await;
    let with_database = detached_startup();
    with_database
        .background_health_checks(Some(&handle), &enabled)
        .await
        .unwrap();
    assert!(!with_database.tasks().is_empty());
    stop_health(&with_database).await;
}

#[tokio::test]
async fn background_health_checks_probe_live_deployments_without_a_database() {
    let (startup, results) = live_router_startup("dep-1");
    startup.install_resources(empty_resources());
    startup
        .background_health_checks(None, &background_health_check_config())
        .await
        .unwrap();
    wait_for_unhealthy(&results).await;
    let snapshot = results.snapshot();
    assert_eq!(snapshot.unhealthy_count, 1);
    assert_eq!(snapshot.healthy_count, 0);
    stop_health(&startup).await;
}

#[tokio::test]
async fn background_health_checks_use_an_installed_deployment_source() {
    let startup = detached_startup();
    let results = Arc::new(HealthResultsCache::default());
    let source = Arc::new(StaticDeployments::new(vec![deployment_spec(
        "gpt-4o",
        "openai/gpt-4o",
        "dep-static",
    )]));
    let mut resources = empty_resources();
    resources.health_results = Some(Arc::clone(&results));
    resources.deployment_source = Some(source);
    startup.install_resources(resources);
    startup
        .background_health_checks(None, &background_health_check_config())
        .await
        .unwrap();
    wait_for_unhealthy(&results).await;
    assert_eq!(results.snapshot().unhealthy_count, 1);
    stop_health(&startup).await;
}

#[tokio::test]
async fn background_health_checks_persist_results_with_a_database() {
    let (fixture, opened) = open_fixture().await;
    let (startup, results) = live_router_startup("dep-db");
    startup
        .background_health_checks(Some(&opened.handle), &background_health_check_config())
        .await
        .unwrap();
    wait_for_unhealthy(&results).await;
    assert_eq!(results.snapshot().unhealthy_count, 1);
    let count = timeout(
        Duration::from_secs(10),
        wait_for_health_rows(&opened.handle.store),
    )
    .await
    .expect("the cycle saves a health check row");
    assert!(count >= 1);
    stop_health(&startup).await;
    close_opened(opened, fixture).await;
}

#[test]
fn live_settings_resolve_the_runtime_ui_allowlist() {
    let config = load_config(
        "general_settings:
  allow_public_health_readiness_details: true
  forward_client_headers_to_llm_api: os.environ/ENABLED
  forward_llm_provider_auth_headers: os.environ/ENABLED
  disable_agents_for_internal_users: os.environ/ENABLED
  allow_agents_for_team_admins: os.environ/ENABLED
  disable_vector_stores_for_internal_users: os.environ/ENABLED
  allow_vector_stores_for_team_admins: os.environ/ENABLED
  disable_custom_api_keys: true
  disable_key_generate_for_org_admin: os.environ/ENABLED
  team_admin_editable_team_fields: [max_budget]\n",
        &[("ENABLED", "true")],
    );
    let startup = detached_startup();
    let settings = startup.general_settings_store(&config);
    let expected = UI_SETTINGS_FIELDS.map(|key| {
        let value = if key == "team_admin_editable_team_fields" {
            JsonValue::Array(vec![JsonValue::String("max_budget".to_owned())])
        } else {
            JsonValue::Bool(true)
        };
        (key.to_owned(), value)
    });
    assert_eq!(settings.resolved(), BTreeMap::from(expected));
}

#[test]
fn general_settings_store_omits_secret_values_from_the_live_projection() {
    let startup = detached_startup();
    let mut config = load_config(
        "general_settings:\n  disable_model_info_refresh: true\n",
        &[],
    );
    config_with_general_document(
        &mut config,
        ConfigObject::from([
            (
                "master_key".to_owned(),
                ConfigValue::Text("sk-literal".to_owned()),
            ),
            (
                "database_url".to_owned(),
                ConfigValue::Text("postgres://secret".to_owned()),
            ),
            (
                "alert_to_webhook_url".to_owned(),
                ConfigValue::Text("https://secret".to_owned()),
            ),
            (
                "disable_model_info_refresh".to_owned(),
                ConfigValue::Bool(true),
            ),
        ]),
    );
    let settings = startup.general_settings_store(&config);
    assert!(settings.get("master_key").is_none());
    assert!(settings.get("database_url").is_none());
    assert!(settings.get("alert_to_webhook_url").is_none());
    assert_eq!(
        settings.get("disable_model_info_refresh"),
        Some(&JsonValue::Bool(true))
    );
    let live = startup.live_general_settings();
    assert!(live.get("master_key").is_none());
    assert_eq!(
        live.get("disable_model_info_refresh"),
        Some(&JsonValue::Bool(true))
    );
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

async fn wait_for_health_rows(store: &PostgresStore) -> i64 {
    loop {
        let rows: i64 = query_value(
            store,
            r#"SELECT count(*)::bigint FROM "LiteLLM_HealthCheckTable" WHERE $1::text IS NOT NULL"#,
            "health",
        )
        .await;
        if rows >= 1 {
            return rows;
        }
        sleep(Duration::from_millis(10)).await;
    }
}

async fn model_info_refresh_builds_or_disables(
    startup: &ProductionStartup,
    empty: &Config,
    env: &Env,
) {
    let settings = startup.general_settings_store(empty);
    let mut refresh = startup
        .model_info_refresh(ModelInfoRefreshRequest {
            config: empty,
            env,
            refresh: None,
            scheduler: None,
            general_settings: settings,
        })
        .await
        .unwrap();
    let ModelInfoRefresh::Private(scheduler) = &refresh else {
        panic!("the default refresh owns a private scheduler");
    };
    assert_eq!(scheduler.state(), SchedulerState::Running);
    assert!(scheduler.get_job(MODEL_INFO_REFRESH_JOB_ID).is_some());
    refresh.shutdown(None).unwrap();
    let disabled = load_config(
        "general_settings:\n  disable_model_info_refresh: true\n",
        &[],
    );
    let disabled_settings = startup.general_settings_store(&disabled);
    let disabled_refresh = startup
        .model_info_refresh(ModelInfoRefreshRequest {
            config: &disabled,
            env,
            refresh: None,
            scheduler: None,
            general_settings: disabled_settings,
        })
        .await
        .unwrap();
    assert!(matches!(disabled_refresh, ModelInfoRefresh::Disabled));
}

async fn model_info_refresh_rejects_bad_settings(startup: &ProductionStartup, empty: &Config) {
    let env = environment_map(&[]);
    let mut malformed_settings = startup.general_settings_store(empty);
    malformed_settings
        .insert(
            "disable_model_info_refresh",
            JsonValue::String("yes".to_owned()),
        )
        .unwrap();
    let error = startup
        .model_info_refresh(ModelInfoRefreshRequest {
            config: empty,
            env: &env,
            refresh: None,
            scheduler: None,
            general_settings: malformed_settings,
        })
        .await
        .err()
        .expect("a non-bool setting is rejected");
    assert_eq!(error.step, "model_info_refresh");
    let bad_env = environment_map(&[("APSCHEDULER_MAX_INSTANCES", "0")]);
    let settings = startup.general_settings_store(empty);
    let bad_env_error = startup
        .model_info_refresh(ModelInfoRefreshRequest {
            config: empty,
            env: &bad_env,
            refresh: None,
            scheduler: None,
            general_settings: settings,
        })
        .await
        .err()
        .expect("a zero max_instances is rejected");
    assert_eq!(bad_env_error.step, "model_info_refresh");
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
    let settings = startup.general_settings_store(&empty);
    let mut tuned = startup
        .model_info_refresh(ModelInfoRefreshRequest {
            config: &empty,
            env: &tuned_env,
            refresh: None,
            scheduler: None,
            general_settings: settings,
        })
        .await
        .unwrap();
    tuned.shutdown(None).unwrap();
}

#[tokio::test]
async fn model_info_refresh_registers_on_a_proxy_scheduler_when_given_one() {
    let startup = detached_startup();
    let env = environment_map(&[]);
    let empty = load_config("", &[]);
    let settings = startup.general_settings_store(&empty);
    let mut scheduler = scheduler();
    let refresh = startup
        .model_info_refresh(ModelInfoRefreshRequest {
            config: &empty,
            env: &env,
            refresh: Some(noop_job()),
            scheduler: Some(&mut scheduler),
            general_settings: settings,
        })
        .await
        .unwrap();
    assert!(matches!(refresh, ModelInfoRefresh::Proxy));
    assert!(scheduler.get_job(MODEL_INFO_REFRESH_JOB_ID).is_some());
    scheduler.shutdown();
}

#[tokio::test]
async fn router_refresh_builds_a_job_that_tolerates_an_empty_router() {
    let startup = detached_startup();
    let env = environment_map(&[]);
    let config = load_config("", &[]);
    let job = startup
        .router_refresh(&config, &env)
        .await
        .unwrap()
        .expect("the router refresh operation exists");
    job().await;
}

#[tokio::test]
async fn configure_timezones_reports_a_missing_directory() {
    let startup = detached_startup();
    let missing = current_dir()
        .unwrap()
        .join("target")
        .join(format!("missing-tz-{}", Uuid::new_v4()));
    let directory = missing.to_str().unwrap();
    let config = load_config("", &[("TZDIR", directory)]);
    let error = startup
        .configure_timezones(&config)
        .await
        .expect_err("the missing timezone directory is rejected");
    assert_eq!(error.step, "configure_timezones");
    assert!(error.to_string().contains("could not be loaded"));
    assert!(error.to_string().contains(directory));
    startup
        .configure_timezones(&load_config("", &[]))
        .await
        .unwrap();
}

#[tokio::test]
async fn configure_timezones_loads_the_configured_directory() {
    let startup = detached_startup();
    let bundled = startup.zone_database().get("Test/Olympus");
    assert!(bundled.err().is_some());
    let root = tempfile::tempdir().unwrap();
    let zone_file = root.path().join("Test").join("Olympus");
    create_dir_all(zone_file.parent().unwrap()).await.unwrap();
    let (_, tzif) = jiff_tzdb::get("Asia/Tokyo").unwrap();
    write(&zone_file, tzif).await.unwrap();
    let directory = root.path().to_str().unwrap();
    let config = load_config("", &[("TZDIR", directory)]);
    startup.configure_timezones(&config).await.unwrap();
    drop(startup.zone_database().get("Test/Olympus").unwrap());
}

#[tokio::test]
async fn background_jobs_registers_supplied_inputs_once() {
    let startup = detached_startup();
    let mut resources = empty_resources();
    resources.background_jobs = Some(job_inputs(Arc::new(OkTuning)));
    startup.install_resources(resources);
    let mut jobs = startup
        .background_jobs()
        .await
        .unwrap()
        .expect("the supplied inputs are registered");
    assert_eq!(jobs.scheduler.state(), SchedulerState::Running);
    assert!(
        jobs.scheduler
            .get_job(PROXY_WORKER_HEARTBEAT_JOB_ID)
            .is_some()
    );
    jobs.scheduler.shutdown();
    assert!(startup.background_jobs().await.unwrap().is_none());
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
    let shutdown = test_shutdown();
    shutdown
        .pause_scheduled_jobs(Some(&mut scheduler))
        .await
        .unwrap();
    assert_eq!(scheduler.state(), SchedulerState::Paused);
    let env = environment_map(&[
        ("SCHEDULED_JOB_SHUTDOWN_FINISH_TIMEOUT_SECONDS", "0"),
        ("SCHEDULED_JOB_SHUTDOWN_CANCEL_TIMEOUT_SECONDS", "0"),
    ]);
    shutdown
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

#[test]
fn live_settings_exclude_coordination_redis_credentials() {
    let startup = detached_startup();
    let mut config = load_config("", &[]);
    let redis = ConfigObject::from([
        (
            "password".to_owned(),
            ConfigValue::Text("literal-password".to_owned()),
        ),
        (
            "sentinel_password".to_owned(),
            ConfigValue::Text("sentinel-secret".to_owned()),
        ),
        (
            "url".to_owned(),
            ConfigValue::Text("redis://user:private@cache:6379".to_owned()),
        ),
    ]);
    config_with_general_document(
        &mut config,
        ConfigObject::from([("coordination_redis".to_owned(), ConfigValue::Object(redis))]),
    );
    let settings = startup.general_settings_store(&config);
    assert!(settings.resolved().is_empty());
    assert!(startup.live_general_settings().resolved().is_empty());
}

#[test]
fn ptu_deployments_read_the_flag_through_shared_secrets_on_boot() {
    let source = "model_list:\n  - model_name: ptu-deployment\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      ptu_count: 10\n";
    let enabled = BootEnv::new(environment(&[]))
        .with_secrets(secret_lookup(Some(managed_state(Some("true")))));
    let mut enabled_config = config_from(source);
    run_without_cache(&enabled, &mut enabled_config).expect("the router installs");
    let enabled_router = enabled.router().expect("the router is installed");
    assert!(enabled_router.catalog_snapshot().models.is_empty());
    let disabled = BootEnv::new(environment(&[]))
        .with_secrets(secret_lookup(Some(managed_state(Some("false")))));
    let mut disabled_config = config_from(source);
    run_without_cache(&disabled, &mut disabled_config).expect("the router installs");
    let disabled_router = disabled.router().expect("the router is installed");
    let snapshot = disabled_router.catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
    assert_eq!(snapshot.models[0].model_name, "ptu-deployment");
}

const PTU_DEPLOYMENT: &str = "model_list:\n  - model_name: ptu-deployment\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      ptu_count: 10\n";

fn ptu_source_with_yaml_flag(value: &str) -> String {
    format!(
        "environment_variables:\n  {PTU_COST_ATTRIBUTION_ENV_VAR}: \"{value}\"\n{PTU_DEPLOYMENT}"
    )
}

fn effective_environment(
    source: &str,
    process: &BTreeMap<String, String>,
    secrets: &SecretLookup,
) -> BTreeMap<String, String> {
    env_overlay(&config_from_yaml(source), process, secrets).expect("the overlay resolves")
}

#[test]
fn ptu_yaml_environment_flag_skips_an_incomplete_deployment() {
    let source = ptu_source_with_yaml_flag("true");
    let effective = effective_environment(
        &source,
        &environment(&[]),
        &SecretLookup::environment_only(),
    );
    let env = BootEnv::new(effective);
    let mut config = config_from(&source);
    run_without_cache(&env, &mut config).expect("the router installs");
    let router = env.router().expect("the router is installed");
    assert!(router.catalog_snapshot().models.is_empty());
}

#[test]
fn ptu_yaml_environment_flag_overrides_the_process_value() {
    let enabled_source = ptu_source_with_yaml_flag("true");
    let enabled_effective = effective_environment(
        &enabled_source,
        &environment(&[(PTU_COST_ATTRIBUTION_ENV_VAR, "false")]),
        &SecretLookup::environment_only(),
    );
    let enabled = BootEnv::new(enabled_effective);
    let mut enabled_config = config_from(&enabled_source);
    run_without_cache(&enabled, &mut enabled_config).expect("the router installs");
    assert!(
        enabled
            .router()
            .expect("the router is installed")
            .catalog_snapshot()
            .models
            .is_empty()
    );
    let disabled_source = ptu_source_with_yaml_flag("false");
    let disabled_effective = effective_environment(
        &disabled_source,
        &environment(&[(PTU_COST_ATTRIBUTION_ENV_VAR, "true")]),
        &SecretLookup::environment_only(),
    );
    let disabled = BootEnv::new(disabled_effective);
    let mut disabled_config = config_from(&disabled_source);
    run_without_cache(&disabled, &mut disabled_config).expect("the router installs");
    let snapshot = disabled
        .router()
        .expect("the router is installed")
        .catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
}

#[test]
fn ptu_yaml_flag_resolved_through_the_manager_enables_attribution() {
    let source = format!(
        "environment_variables:\n  {PTU_COST_ATTRIBUTION_ENV_VAR}: \"os.environ/SOURCE_FLAG\"\n{PTU_DEPLOYMENT}"
    );
    let (lookup, reads) = map_lookup(&[("SOURCE_FLAG", "true")]);
    let effective =
        effective_environment(&source, &environment(&[("SOURCE_FLAG", "false")]), &lookup);
    assert_eq!(
        effective
            .get(PTU_COST_ATTRIBUTION_ENV_VAR)
            .map(String::as_str),
        Some("true")
    );
    let env = BootEnv::new(effective).with_secrets(lookup);
    let mut config = config_from(&source);
    run_without_cache(&env, &mut config).expect("the router installs");
    let router = env.router().expect("the router is installed");
    assert!(router.catalog_snapshot().models.is_empty());
    assert!(
        recorded_reads(&reads)
            .iter()
            .any(|name| name == "SOURCE_FLAG")
    );
}

#[test]
fn ptu_manager_hosted_count_resolves_on_boot() {
    let source = "model_list:\n  - model_name: ptu-deployment\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      ptu_count: os.environ/PTU_COUNT\n";
    let (lookup, reads) = map_lookup(&[("PTU_COUNT", "10")]);
    let env =
        BootEnv::new(environment(&[(PTU_COST_ATTRIBUTION_ENV_VAR, "true")])).with_secrets(lookup);
    let mut config = config_from(source);
    run_without_cache(&env, &mut config).expect("the router installs");
    let router = env.router().expect("the router is installed");
    assert!(router.catalog_snapshot().models.is_empty());
    assert!(
        recorded_reads(&reads)
            .iter()
            .any(|name| name == "PTU_COUNT")
    );
}

const PTU_RESERVATION_WITHOUT_ID: &str = "environment_variables:\n  LITELLM_ENABLE_PTU_COST_ATTRIBUTION: \"true\"\nmodel_list:\n  - model_name: ptu-deployment\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      team_id: team-a\n      ptu_count: 10\n      cost_per_ptu_per_hour: 2.5\n      ptu_effective_from: \"2026-01-01T00:00:00Z\"\n";

const PTU_RESERVATION_WITH_ID: &str = "environment_variables:\n  LITELLM_ENABLE_PTU_COST_ATTRIBUTION: \"true\"\nmodel_list:\n  - model_name: ptu-deployment\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: ptu-id\n      team_id: team-a\n      ptu_count: 10\n      cost_per_ptu_per_hour: 2.5\n      ptu_effective_from: \"2026-01-01T00:00:00Z\"\n";

#[test]
fn ptu_complete_reservation_without_explicit_id_is_skipped_with_attribution_enabled() {
    let effective = effective_environment(
        PTU_RESERVATION_WITHOUT_ID,
        &environment(&[]),
        &SecretLookup::environment_only(),
    );
    let env = BootEnv::new(effective);
    let mut config = config_from(PTU_RESERVATION_WITHOUT_ID);
    run_without_cache(&env, &mut config).expect("the router installs");
    let snapshot = env
        .router()
        .expect("the router is installed")
        .catalog_snapshot();
    assert!(snapshot.models.is_empty());
    let control_effective = effective_environment(
        PTU_RESERVATION_WITH_ID,
        &environment(&[]),
        &SecretLookup::environment_only(),
    );
    let control = BootEnv::new(control_effective);
    let mut control_config = config_from(PTU_RESERVATION_WITH_ID);
    run_without_cache(&control, &mut control_config).expect("the router installs");
    let control_snapshot = control
        .router()
        .expect("the router is installed")
        .catalog_snapshot();
    assert_eq!(control_snapshot.models.len(), 1);
    assert_eq!(control_snapshot.models[0].model_name, "ptu-deployment");
}

#[test]
fn ptu_out_of_bounds_deployments_are_skipped_without_attribution() {
    let source = "model_list:\n  - model_name: too-many\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: too-many\n      team_id: team-a\n      ptu_count: 1000001\n      cost_per_ptu_per_hour: 2.5\n      ptu_effective_from: \"2026-01-01T00:00:00Z\"\n  - model_name: inverted\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: inverted\n      team_id: team-a\n      ptu_count: 10\n      cost_per_ptu_per_hour: 2.5\n      ptu_effective_from: \"2026-06-01T00:00:00Z\"\n      ptu_effective_to: \"2026-01-01T00:00:00Z\"\n  - model_name: boundary\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: boundary\n      team_id: team-a\n      ptu_count: 1000000\n      cost_per_ptu_per_hour: 1000000\n      ptu_effective_from: \"2026-01-01T00:00:00Z\"\n      ptu_effective_to: \"2026-01-01T00:00:01Z\"\n";
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from(source);
    run_without_cache(&env, &mut config).expect("the router installs");
    let snapshot = env
        .router()
        .expect("the router is installed")
        .catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
    assert_eq!(snapshot.models[0].model_name, "boundary");
}

#[test]
fn ptu_manager_hosted_out_of_bounds_count_is_skipped_without_attribution() {
    let source = "model_list:\n  - model_name: ptu-deployment\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: ptu-id\n      team_id: team-a\n      ptu_count: os.environ/PTU_COUNT\n      cost_per_ptu_per_hour: 2.5\n      ptu_effective_from: \"2026-01-01T00:00:00Z\"\n";
    let (lookup, _reads) = map_lookup(&[("PTU_COUNT", "1000001")]);
    let env = BootEnv::new(environment(&[])).with_secrets(lookup);
    let mut config = config_from(source);
    run_without_cache(&env, &mut config).expect("the router installs");
    let snapshot = env
        .router()
        .expect("the router is installed")
        .catalog_snapshot();
    assert!(snapshot.models.is_empty());
}

#[tokio::test]
async fn ptu_flag_reads_the_production_vault_transport_off_tokio() {
    let vault = MockVault::start("{\"data\":{\"data\":{\"key\":\"true\"}}}");
    let mut vault_env = environment(&[("HCP_VAULT_TOKEN", "vault-token")]);
    vault_env.insert("HCP_VAULT_ADDR".to_owned(), vault.url());
    let state = select_secret_manager(
        Some("hashicorp_vault"),
        &KeyManagementSettings::default(),
        None,
        &vault_env,
        None,
    )
    .expect("the vault manager selects");
    let env = BootEnv::new(environment(&[])).with_secrets(secret_lookup(Some(state)));
    let mut config = config_from(PTU_DEPLOYMENT);
    run_without_cache(&env, &mut config).expect("the router installs");
    let router = env.router().expect("the router is installed");
    assert!(router.catalog_snapshot().models.is_empty());
    let requests = vault.requests();
    assert!(
        requests
            .iter()
            .any(|head| { head.contains("/v1/secret/data/LITELLM_ENABLE_PTU_COST_ATTRIBUTION") })
    );
}

struct CountingManager {
    reads: Arc<Mutex<Vec<String>>>,
    answer: Option<&'static str>,
}

impl CustomSecretManager for CountingManager {
    fn secret_manager_name(&self) -> &'static str {
        "counting"
    }

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        optional_params: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, Option<SecretString>> {
        let result = self.sync_read_secret(secret_name, optional_params);
        Box::pin(async move { result })
    }

    fn sync_read_secret(
        &self,
        secret_name: &str,
        _optional_params: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        self.reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(secret_name.to_owned());
        if secret_name == PTU_COST_ATTRIBUTION_ENV_VAR {
            Ok(self.answer.map(SecretString::from))
        } else {
            Ok(None)
        }
    }
}

fn counting_lookup(answer: Option<&'static str>) -> (SecretLookup, Arc<Mutex<Vec<String>>>) {
    let reads = Arc::new(Mutex::new(Vec::new()));
    let handle: Arc<dyn CustomSecretManager> = Arc::new(CountingManager {
        reads: Arc::clone(&reads),
        answer,
    });
    let state = ManagerState {
        client: SecretManagerClient::Custom(handle),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::Custom),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
    };
    (secret_lookup(Some(state)), reads)
}

fn recorded_reads(reads: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    reads.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

struct MapManager {
    reads: Arc<Mutex<Vec<String>>>,
    answers: &'static [(&'static str, &'static str)],
}

impl CustomSecretManager for MapManager {
    fn secret_manager_name(&self) -> &'static str {
        "map"
    }

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        optional_params: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, Option<SecretString>> {
        let result = self.sync_read_secret(secret_name, optional_params);
        Box::pin(async move { result })
    }

    fn sync_read_secret(
        &self,
        secret_name: &str,
        _optional_params: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        self.reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(secret_name.to_owned());
        Ok(self
            .answers
            .iter()
            .find(|(name, _)| *name == secret_name)
            .map(|(_, value)| SecretString::from(*value)))
    }
}

fn map_lookup(
    answers: &'static [(&'static str, &'static str)],
) -> (SecretLookup, Arc<Mutex<Vec<String>>>) {
    let reads = Arc::new(Mutex::new(Vec::new()));
    let handle: Arc<dyn CustomSecretManager> = Arc::new(MapManager {
        reads: Arc::clone(&reads),
        answers,
    });
    let state = ManagerState {
        client: SecretManagerClient::Custom(handle),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::Custom),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
    };
    (secret_lookup(Some(state)), reads)
}

#[test]
fn ptu_absent_environment_reference_skips_the_flag_read() {
    let source = "model_list:\n  - model_name: ptu-deployment\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      ptu_count: os.environ/PTU_COUNT_UNSET\n";
    let (lookup, reads) = counting_lookup(Some("true"));
    let env = BootEnv::new(environment(&[])).with_secrets(lookup);
    let mut config = config_from(source);
    run_without_cache(&env, &mut config).expect("the router installs");
    let snapshot = env
        .router()
        .expect("the router is installed")
        .catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
    assert!(
        !recorded_reads(&reads)
            .iter()
            .any(|name| name == PTU_COST_ATTRIBUTION_ENV_VAR)
    );
}

#[test]
fn ptu_database_model_skips_the_flag_read() {
    let source = "model_list:\n  - model_name: db-deployment\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      db_model: true\n      ptu_count: 10\n";
    let (lookup, reads) = counting_lookup(Some("true"));
    let env = BootEnv::new(environment(&[])).with_secrets(lookup);
    let mut config = config_from(source);
    run_without_cache(&env, &mut config).expect("the router installs");
    let snapshot = env
        .router()
        .expect("the router is installed")
        .catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
    assert!(
        !recorded_reads(&reads)
            .iter()
            .any(|name| name == PTU_COST_ATTRIBUTION_ENV_VAR)
    );
}
