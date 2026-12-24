#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs;
use std::ptr::addr_eq;
use std::sync::Arc;

use betterlite_cache::disk::Clock as CacheClock;
use betterlite_config::loader::ConfigError;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::config_param_cache::Settings as ParamCacheSettings;
use betterlite_config::spend_queue::{DEFAULT_LOCK_TTL_ENV, DEFAULT_LOCK_TTL_SECONDS};
use betterlite_config::types::{GeneralSettings, ProxyTrust};
use betterlite_core::model_catalog_fetch::FetchError;
use betterlite_db::table_ops::TableOpsError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings};
use betterlite_server_inference::router_preview_validation::catalog::AutoRouterCatalog as _;
use betterlite_server_ops::config_param_cache::ConfigParamCacheError;
use betterlite_server_ops::periodic_reloads::sources::CatalogSourceError;
use rstest::rstest;
use tempfile::NamedTempFile;
use tracing::subscriber::set_default;

use super::build;
use crate::deployment_sync::ports::ConfigParams as _;
use crate::lifespan::error::LifespanError;
use crate::lifespan::sync_wiring::values::sync_values;
use crate::lifespan::tests::handoff_support::{Extra, HandoffSetup, PLAIN, start_handoff};

const CONFIG: &str = "general_settings:\n  master_key: sk-test\n";
const BAD_LOOK_AHEAD_CONFIG: &str = "general_settings:\n  master_key: sk-test\nenvironment_variables:\n  SPEND_LOG_PARTITION_PRECREATE_AHEAD: \"soon\"\n";
const STAGGER_CONFIG: &str = "general_settings:\n  master_key: sk-test\n  scheduled_job_stagger:\n    identity: pod-config\n";
const RUNS_METRIC: &str = "litellm_spend_log_cleanup_runs_total";
const MISSING_SYNC: &str = "subscriber stop without a deployment sync";
const WARNING_CONFIG: &str = "general_settings:\n  master_key: sk-test\n  fail_closed_rate_limit_enforcement: true\n  dangerously_allow_mock_testing_request_params: true\n";
const MOCK_WARNING: &str = "DANGEROUS SETTING ENABLED";
const FAIL_CLOSED_WARNING: &str =
    "general_settings.fail_closed_rate_limit_enforcement is enabled but no Redis is configured";

#[tokio::test]
async fn handoff_model_sync_reloads_with_database() {
    let with_database = HandoffSetup {
        extras: &[Extra::Database],
        ..PLAIN
    };
    let handoff = start_handoff(with_database).await;
    let sync = &handoff.started().model_sync;
    assert!(addr_eq(
        Arc::as_ptr(&sync.reload_sources.beta_headers),
        Arc::as_ptr(&sync.beta_headers)
    ));
    assert_eq!(
        sync.config_params.read("general_settings").await.unwrap(),
        None
    );
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_model_sync_reloads_without_database() {
    let handoff = start_handoff(PLAIN).await;
    let sync = &handoff.started().model_sync;
    assert!(addr_eq(
        Arc::as_ptr(&sync.reload_sources.beta_headers),
        Arc::as_ptr(&sync.beta_headers)
    ));
    let Err(error) = sync.config_params.read("general_settings").await else {
        panic!("the read must fail without a database pool");
    };
    assert_eq!(error.name, "general_settings");
    let cause = error
        .source
        .downcast_ref::<ConfigParamCacheError<Infallible>>()
        .unwrap();
    match cause {
        ConfigParamCacheError::Table { source } => {
            assert!(
                matches!(source, TableOpsError::MissingAttribute { name } if name == "litellm_config")
            );
        }
        ConfigParamCacheError::Database { .. }
        | ConfigParamCacheError::Cache { .. }
        | ConfigParamCacheError::Decode { .. } => panic!("expected a table error"),
    }
    handoff.stop().await;
}

#[test]
fn handoff_model_sync_reloads_reports_the_reload_sources_step() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(CONFIG)
    .unwrap();
    let clock: CacheClock = Arc::new(|| 1_000.0_f64);
    let general = GeneralSettings {
        cipher: CipherSettings {
            signing_key: None,
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        master_key: None,
    };
    let values = sync_values(&general, ParamCacheSettings::default(), clock).unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let environment = BTreeMap::from([("AIOHTTP_TRUST_ENV".to_owned(), "maybe".to_owned())]);
    let Err(error) = build(&config, &environment, &client, &values, None) else {
        panic!("a broken proxy environment should stop the step");
    };
    assert_eq!(error.step, "reload_sources");
    let source = error.source.downcast_ref::<CatalogSourceError>().unwrap();
    assert!(matches!(
        source,
        CatalogSourceError::Fetch {
            source: FetchError::Proxy { .. }
        }
    ));
}

#[tokio::test]
async fn handoff_model_sync_leases_without_redis_have_no_cache() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    assert!(started.usage_redis.is_none());
    assert!(started.buffer_redis.is_none());
    let leases = &started.model_sync.spend_leases;
    assert!(leases.manager.cache.is_none());
    assert_eq!(leases.manager.default_ttl_seconds, DEFAULT_LOCK_TTL_SECONDS);
    // B10375 fills the slot when the server installs its logging wiring
    assert!(leases.events.get().is_none());
    handoff.stop().await;
}

#[rstest]
#[case::usage(Extra::Usage)]
#[case::buffer_fallback(Extra::Buffer)]
#[tokio::test]
async fn handoff_model_sync_leases_lock_over_the_startup_redis(#[case] extra: Extra) {
    let extras = [extra];
    let setup = HandoffSetup {
        extras: &extras,
        ..PLAIN
    };
    let handoff = start_handoff(setup).await;
    let started = handoff.started();
    let leases = &started.model_sync.spend_leases;
    let locked = leases.manager.cache.as_ref().unwrap();
    let startup_redis = started.buffer_redis.as_ref().unwrap();
    assert!(Arc::ptr_eq(&locked.cache, startup_redis));
    assert!(leases.events.get().is_none());
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_model_sync_leases_read_the_lock_ttl() {
    let setup = HandoffSetup {
        environment: &[(DEFAULT_LOCK_TTL_ENV, "120")],
        ..PLAIN
    };
    let handoff = start_handoff(setup).await;
    let manager = &handoff.started().model_sync.spend_leases.manager;
    assert_eq!(manager.default_ttl_seconds, 120_i64);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_model_sync_leases_stop_start_on_a_bad_lock_ttl() {
    let setup = HandoffSetup {
        environment: &[(DEFAULT_LOCK_TTL_ENV, "soon")],
        ..PLAIN
    };
    let handoff = start_handoff(setup).await;
    let Some(LifespanError::Step(error)) = handoff.startup.as_ref().err() else {
        panic!("a lock TTL that is not a number should stop the start");
    };
    assert_eq!(error.step, "spend_leases");
    assert!(
        handoff
            .entries()
            .iter()
            .any(|entry| entry == "startup_event")
    );
    handoff.close().await;
}

fn stopped_both_subscribers(entries: &[String]) {
    assert!(entries.iter().any(|entry| entry == "step StopConfigSync"));
    assert!(
        entries
            .iter()
            .any(|entry| entry == "step StopAuthInvalidation")
    );
    assert!(!entries.iter().any(|entry| entry == MISSING_SYNC));
}

#[tokio::test]
async fn handoff_model_sync_deployment_with_a_database_reads_through_and_hands_stop_the_sync() {
    let with_database = HandoffSetup {
        extras: &[Extra::Database],
        ..PLAIN
    };
    let handoff = start_handoff(with_database).await;
    let started = handoff.started();
    let sync = &started.model_sync;
    assert!(sync.model_read_through.is_some());
    assert!(sync.deployment_sync.catalog().is_none());
    let stopped = started.stop.deployment_sync.as_ref().unwrap();
    assert!(Arc::ptr_eq(stopped, &sync.deployment_sync));
    assert!(started.prometheus_registry.get(RUNS_METRIC).is_none());
    (sync.cleanup_job)().await;
    assert!(started.prometheus_registry.get(RUNS_METRIC).is_some());
    stopped_both_subscribers(&handoff.stop().await);
}

#[tokio::test]
async fn handoff_model_sync_deployment_without_a_database_keeps_the_port_and_catalog() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let sync = &started.model_sync;
    assert!(sync.model_read_through.is_none());
    sync.sync_port.add_deployment().await;
    assert!(sync.deployment_sync.catalog().is_none());
    let stopped = started.stop.deployment_sync.as_ref().unwrap();
    assert!(Arc::ptr_eq(stopped, &sync.deployment_sync));
    stopped_both_subscribers(&handoff.stop().await);
}

#[rstest]
#[case::configured(STAGGER_CONFIG, &[], Some("pod-config"), "pod-config")]
#[case::pod_name(CONFIG, &[("POD_NAME", "pod-env")], None, "pod-env")]
#[tokio::test]
async fn handoff_model_sync_deployment_job_settings_read_the_stagger_identity(
    #[case] config: &str,
    #[case] environment: &[(&str, &str)],
    #[case] configured: Option<&str>,
    #[case] host: &str,
) {
    let setup = HandoffSetup {
        config,
        environment,
        ..PLAIN
    };
    let handoff = start_handoff(setup).await;
    let settings = &handoff.started().model_sync.job_settings;
    assert!(settings.identity.starts_with(host));
    assert_eq!(settings.stagger.identity.as_deref(), configured);
    assert_eq!(settings.timezone, None);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_model_sync_deployment_stops_start_on_a_bad_partition_look_ahead() {
    let setup = HandoffSetup {
        config: BAD_LOOK_AHEAD_CONFIG,
        ..PLAIN
    };
    let handoff = start_handoff(setup).await;
    let Some(LifespanError::Step(error)) = handoff.startup.as_ref().err() else {
        panic!("a partition look-ahead that is not a number should stop the start");
    };
    assert_eq!(error.step, "spend_storage_policy");
    assert!(error.source.downcast_ref::<ConfigError>().is_some());
    handoff.close().await;
}

#[tokio::test]
async fn handoff_model_sync_deployment_keeps_the_startup_warnings() {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(log.reopen().unwrap())
        .with_ansi(false)
        .finish();
    let guard = set_default(subscriber);
    let setup = HandoffSetup {
        config: WARNING_CONFIG,
        ..PLAIN
    };
    let handoff = start_handoff(setup).await;
    drop(guard);
    let text = fs::read_to_string(log.path()).unwrap();
    let mock = text.find(MOCK_WARNING).unwrap();
    let fail_closed = text.find(FAIL_CLOSED_WARNING).unwrap();
    assert!(mock < fail_closed);
    handoff.stop().await;
}
