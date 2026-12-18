#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr::addr_eq;
use std::sync::{Arc, Mutex};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::catalog_source::{
    LOCAL_MODEL_COST_MAP_ENV, MODEL_COST_MAP_URL_ENV,
};
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::fetch_policy::retry::JitterSource as _;
use betterlite_models::reload::ReloadOutcome;
use betterlite_models::source::SourceKind;
use betterlite_server_ops::periodic_reloads::sources::JitterFactory as _;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use rust_decimal::Decimal;

use super::{CatalogJitter, ReloadBuild, ReloadSourceInputs, reload_sources};

const CONFIG: &str = "general_settings:\n  master_key: sk-test\n";
const UNREACHABLE_URL: &str = "http://127.0.0.1:1/unreachable";

fn proxied_client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
        .expect("the proxy policy resolves");
    ProxiedClient::outbound(&Arc::new(policy)).expect("the client builds")
}

fn local_environment() -> BTreeMap<String, String> {
    BTreeMap::from([
        (LOCAL_MODEL_COST_MAP_ENV.to_owned(), "True".to_owned()),
        (
            MODEL_COST_MAP_URL_ENV.to_owned(),
            UNREACHABLE_URL.to_owned(),
        ),
    ])
}

fn local_config(environment: &BTreeMap<String, String>) -> Config {
    ConfigLoader {
        lookup: environment.clone(),
    }
    .load(CONFIG)
    .expect("the config loads")
}

fn local_build(environment: &BTreeMap<String, String>) -> ReloadBuild {
    let config = local_config(environment);
    let client = proxied_client();
    reload_sources(ReloadSourceInputs {
        config: &config,
        environment,
        client: &client,
    })
    .expect("the reload sources build")
}

#[tokio::test]
async fn reload_sources_share_one_instance() {
    let environment = local_environment();
    let build = local_build(&environment);
    assert!(addr_eq(
        Arc::as_ptr(&build.sources.beta_headers),
        Arc::as_ptr(&build.beta_headers)
    ));
    let before = build.cost_map.current.load();
    let ReloadOutcome::Reloaded(snapshot) = build.sources.cost_map.refetch_cost_map().await else {
        panic!("the local cost map should reload");
    };
    assert_eq!(snapshot.provenance.kind, SourceKind::Local);
    assert!(!Arc::ptr_eq(&before, &snapshot));
    assert!(Arc::ptr_eq(&build.cost_map.current.load(), &snapshot));
}

#[tokio::test]
async fn reload_sources_local_cost_map_adopts_the_bundled_catalog() {
    let environment = local_environment();
    let build = local_build(&environment);
    let ReloadOutcome::Reloaded(snapshot) = build.sources.cost_map.refetch_cost_map().await else {
        panic!("the local cost map should reload without a network");
    };
    assert_eq!(snapshot.provenance.kind, SourceKind::Local);
    assert!(snapshot.provenance.is_env_forced);
    assert!(snapshot.provenance.url.is_none());
    assert!(snapshot.catalog.adopted_size > 0);
    assert!(Arc::ptr_eq(&build.cost_map.current.load(), &snapshot));
}

#[rstest]
#[case::zero_seed(0_u64)]
#[case::one_seed(1_u64)]
#[case::small_seed(7_u64)]
#[case::max_seed(u64::MAX)]
fn reload_sources_jitter_stays_below_one(#[case] seed: u64) {
    let factory = CatalogJitter {
        random: Mutex::new(StdRng::seed_from_u64(seed)),
    };
    let mut source = factory.create();
    let mut nonzero = false;
    for _ in 0_u32..256_u32 {
        let draw = source.unit_interval();
        assert!(draw >= Decimal::ZERO);
        assert!(draw < Decimal::ONE);
        nonzero |= draw > Decimal::ZERO;
    }
    assert!(nonzero);
    let mut forked = factory.create();
    let forked_draw = forked.unit_interval();
    assert!(forked_draw >= Decimal::ZERO);
    assert!(forked_draw < Decimal::ONE);
}
