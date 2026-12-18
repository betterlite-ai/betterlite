#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::ptr::addr_eq;
use std::sync::Arc;

use betterlite_cache::disk::Clock as CacheClock;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::config_param_cache::Settings as ParamCacheSettings;
use betterlite_config::types::{GeneralSettings, ProxyTrust};
use betterlite_core::model_catalog_fetch::FetchError;
use betterlite_db::table_ops::TableOpsError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings};
use betterlite_server_ops::config_param_cache::ConfigParamCacheError;

use super::build;
use crate::deployment_sync::ports::ConfigParams as _;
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
    let error = match sync.config_params.read("general_settings").await {
        Ok(_) => panic!("the read must fail against the empty database"),
        Err(error) => error,
    };
    assert_eq!(error.name, "general_settings");
    let cause = error
        .source
        .downcast_ref::<ConfigParamCacheError<Infallible>>()
        .unwrap();
    assert!(cause.database_source().is_some());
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
    let error = match sync.config_params.read("general_settings").await {
        Ok(_) => panic!("the read must fail without a database pool"),
        Err(error) => error,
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
