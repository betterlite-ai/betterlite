#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::ptr::addr_eq;
use std::sync::Arc;

use betterlite_cache::disk::Clock as CacheClock;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::config_param_cache::Settings as ParamCacheSettings;
use betterlite_config::spend_queue::{DEFAULT_LOCK_TTL_ENV, DEFAULT_LOCK_TTL_SECONDS};
use betterlite_config::types::{GeneralSettings, ProxyTrust};
use betterlite_core::model_catalog_fetch::FetchError;
use betterlite_db::table_ops::TableOpsError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings};
use betterlite_server_ops::config_param_cache::ConfigParamCacheError;
use rstest::rstest;

use super::build;
use crate::deployment_sync::ports::ConfigParams as _;
use crate::lifespan::error::LifespanError;
use crate::lifespan::sync_wiring::reload_sources::ReloadSourcesError;
use crate::lifespan::sync_wiring::values::sync_values;
use crate::lifespan::tests::handoff_support::{Extra, HandoffSetup, PLAIN, start_handoff};

const CONFIG: &str = "general_settings:\n  master_key: sk-test\n";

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
    let source = error.source.downcast_ref::<ReloadSourcesError>().unwrap();
    assert!(matches!(
        source,
        ReloadSourcesError::Fetch {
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
