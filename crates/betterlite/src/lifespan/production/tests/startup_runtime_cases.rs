use std::collections::BTreeMap;
use std::env::current_dir;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::settings::settings_rules::UI_SETTINGS_FIELDS;
use betterlite_config::types::Config;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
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
use rstest::rstest;
use secrecy::SecretString;
use tokio::fs::{create_dir_all, write};
use tokio::runtime::Handle;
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
use crate::config_boot::test_support::{config_from_yaml, managed_state, secret_lookup};
use crate::job_scheduler::SchedulerState;
use crate::lifespan::ports::{Env, ModelInfoRefreshRequest, ShutdownSteps as _, StartupSteps as _};
use crate::lifespan::production::ProductionStartup;
use crate::lifespan::router_boot::tests::support::{
    BootEnv, config_from, config_with_lookup, environment, inject_models, model_with_info, number,
    object, run_without_cache, text,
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

// An incomplete PTU deployment is skipped only while attribution is on, so the snapshot shows which flag boot read.
fn booted_models(env: &BootEnv, source: &str) -> usize {
    let mut config = config_from(source);
    let params = object(vec![("model", text("openai/gpt-4o"))]);
    let info = object(vec![("ptu_count", number(10))]);
    inject_models(
        &mut config,
        vec![model_with_info("ptu-deployment", params, info)],
    );
    run_without_cache(env, &mut config).expect("the router installs");
    env.router()
        .expect("the router is installed")
        .catalog_snapshot()
        .models
        .len()
}

#[test]
fn ptu_deployments_read_the_flag_through_shared_secrets_on_boot() {
    let enabled = BootEnv::new(environment(&[]))
        .with_secrets(secret_lookup(Some(managed_state(Some("true")))));
    assert_eq!(booted_models(&enabled, "{}"), 0);
    let disabled = BootEnv::new(environment(&[]))
        .with_secrets(secret_lookup(Some(managed_state(Some("false")))));
    assert_eq!(booted_models(&disabled, "{}"), 1);
    let environment_only = BootEnv::new(environment(&[]));
    assert_eq!(booted_models(&environment_only, "{}"), 1);
}

// Answers only away from a Tokio thread, the way an HTTP manager refuses a blocking send inside the runtime.
struct OffRuntimeManager;

impl CustomSecretManager for OffRuntimeManager {
    fn secret_manager_name(&self) -> &'static str {
        "off-runtime"
    }

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        optional_params: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, Option<SecretString>> {
        let answer = self.sync_read_secret(secret_name, optional_params);
        Box::pin(async move { answer })
    }

    fn sync_read_secret(
        &self,
        secret_name: &str,
        _optional_params: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        if Handle::try_current().is_ok() {
            return Err(CustomSecretError::NotImplemented {
                manager: "off-runtime".to_owned(),
                method: "sync_read_secret",
            });
        }
        Ok((secret_name == PTU_COST_ATTRIBUTION_ENV_VAR).then(|| SecretString::from("True")))
    }
}

#[tokio::test]
async fn boot_reads_the_flag_away_from_the_tokio_runtime() {
    let handle: Arc<dyn CustomSecretManager> = Arc::new(OffRuntimeManager);
    let mut secrets = SecretLookup::environment_only();
    secrets.manager = Arc::new(RwLock::new(Some(Arc::new(ManagerState {
        client: SecretManagerClient::Custom(handle),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::Custom),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
    }))));
    let env = BootEnv::new(environment(&[])).with_secrets(secrets);
    assert_eq!(booted_models(&env, "{}"), 0);
}

#[rstest]
#[case::yaml_enables("true", "false", 0_usize)]
#[case::yaml_disables("false", "true", 1_usize)]
fn ptu_flag_on_boot_reads_the_yaml_environment_over_the_process_value(
    #[case] yaml: &str,
    #[case] process: &str,
    #[case] expected: usize,
) {
    let source = format!("environment_variables:\n  {PTU_COST_ATTRIBUTION_ENV_VAR}: \"{yaml}\"\n");
    let effective = env_overlay(
        &config_from_yaml(&source),
        &environment(&[(PTU_COST_ATTRIBUTION_ENV_VAR, process)]),
        &SecretLookup::environment_only(),
    )
    .expect("the overlay resolves");
    assert_eq!(booted_models(&BootEnv::new(effective), &source), expected);
}

const TEAM_RESERVATION: &str = "
environment_variables:
  TEAM: team-b
model_list:
  - model_name: team-chat
    litellm_params: {model: openai/gpt-4o}
    model_info: {team_id: os.environ/TEAM, team_public_model_name: public-chat}
";

// load_config resolves model_info before environment_variables applies, so the process value names the team.
#[test]
fn boot_resolves_model_info_references_before_the_yaml_overlay() {
    let process = environment(&[("TEAM", "team-a")]);
    let effective = env_overlay(
        &config_from_yaml(TEAM_RESERVATION),
        &process,
        &SecretLookup::environment_only(),
    )
    .expect("the overlay resolves");
    assert_eq!(effective.get("TEAM").map(String::as_str), Some("team-b"));
    let env = BootEnv::new(effective);
    let mut config = config_with_lookup(TEAM_RESERVATION, &[("TEAM", "team-a")]);
    run_without_cache(&env, &mut config).expect("the router installs");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    assert_eq!(
        snapshot.models[0].model_info.get("team_id"),
        Some(&Json::Text("team-a".to_owned()))
    );
}

#[rstest]
#[case::declared_id("id: reserved-id, ", 1_usize)]
#[case::generated_id("", 0_usize)]
fn boot_registers_an_attributed_reservation_only_with_its_own_id(
    #[case] declared: &str,
    #[case] expected: usize,
) {
    let source = format!(
        "model_list:\n  - model_name: reserved\n    litellm_params: {{model: openai/gpt-4o}}\n    model_info: {{{declared}ptu_count: 2, cost_per_ptu_per_hour: 3, ptu_effective_from: '2026-01-01T00:00:00Z', team_id: team-a}}\n"
    );
    let env = BootEnv::new(environment(&[(PTU_COST_ATTRIBUTION_ENV_VAR, "true")]));
    let mut config = config_from(&source);
    run_without_cache(&env, &mut config).expect("the router installs");
    let router = env.router().expect("the router is installed");
    assert_eq!(router.catalog_snapshot().models.len(), expected);
}

#[test]
fn boot_rejects_malformed_ptu_values_from_the_environment() {
    let source = "model_list:\n  - model_name: chat\n    litellm_params: {model: openai/gpt-4o}\n    model_info: {ptu_count: os.environ/COUNT}\n";
    let mut config = config_with_lookup(source, &[("COUNT", "sensitive")]);
    let env = BootEnv::new(environment(&[]));
    let error = run_without_cache(&env, &mut config).unwrap_err();
    assert!(error.to_string().contains("ptu_count"));
    assert!(!format!("{error:?}").contains("sensitive"));
    assert!(env.router().is_none());
}
