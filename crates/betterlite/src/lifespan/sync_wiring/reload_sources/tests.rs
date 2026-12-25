#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr::addr_eq;
use std::sync::{Arc, Mutex};

use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::catalog_source::{
    LOCAL_MODEL_COST_MAP_ENV, MODEL_COST_MAP_URL_ENV,
};
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_core::model_catalog_fetch::HttpFetch;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::fetch_policy::retry::JitterSource as _;
use betterlite_models::reload::{NoRuntimeRegistrations, ReloadOutcome};
use betterlite_models::source::SourceKind;
use betterlite_server_ops::periodic_reloads::sources::{JitterFactory as _, catalog_service};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::{CatalogJitter, ReloadBuild, ReloadSourceInputs, reload_sources};

const CONFIG: &str = "general_settings:\n  master_key: sk-test\n";
const TRUST_ENV_CONFIG: &str = concat!(
    "general_settings:\n  master_key: sk-test\n",
    "litellm_settings:\n  aiohttp_trust_env: true\n",
);
const DISABLE_TRUST_ENV_CONFIG: &str = concat!(
    "general_settings:\n  master_key: sk-test\n",
    "litellm_settings:\n",
    "  aiohttp_trust_env: true\n",
    "  disable_aiohttp_trust_env: true\n",
);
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

fn load_config(source: &str, environment: &BTreeMap<String, String>) -> Config {
    ConfigLoader {
        lookup: environment.clone(),
    }
    .load(source)
    .expect("the config loads")
}

fn local_config(environment: &BTreeMap<String, String>) -> Config {
    load_config(CONFIG, environment)
}

async fn observe_request(listener: TcpListener, seen: Arc<Mutex<Option<String>>>) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
    }
    let Ok(text) = String::from_utf8(head) else {
        return;
    };
    let line = text.lines().next().unwrap_or_default().to_owned();
    *seen.lock().unwrap() = Some(line);
    stream
        .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
}

async fn run_observers(
    build: &ReloadBuild,
    target: TcpListener,
    proxy: TcpListener,
) -> (Option<String>, Option<String>) {
    let target_seen = Arc::new(Mutex::new(None));
    let proxy_seen = Arc::new(Mutex::new(None));
    let mut tasks = JoinSet::new();
    tasks.spawn(observe_request(target, Arc::clone(&target_seen)));
    tasks.spawn(observe_request(proxy, Arc::clone(&proxy_seen)));
    let outcome = build.sources.cost_map.refetch_cost_map().await;
    tasks.abort_all();
    assert!(matches!(outcome, ReloadOutcome::Unavailable(_)));
    let target_request = target_seen.lock().unwrap().clone();
    let proxy_request = proxy_seen.lock().unwrap().clone();
    (target_request, proxy_request)
}

async fn observed_route(
    config_source: &str,
    proxy_value: &str,
    extra: &[(&str, &str)],
) -> (Option<String>, Option<String>) {
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_address = target.local_addr().unwrap();
    let proxy_address = proxy.local_addr().unwrap().to_string();
    let mut environment: BTreeMap<String, String> = extra
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    environment.insert(
        "HTTP_PROXY".to_owned(),
        proxy_value.replace("PROXY", &proxy_address),
    );
    environment.insert(
        MODEL_COST_MAP_URL_ENV.to_owned(),
        format!("http://{target_address}/unreachable"),
    );
    let config = load_config(config_source, &environment);
    let build = sources_over(&config, &environment);
    run_observers(&build, target, proxy).await
}

// start's service over a fresh store and its fetch over the config's proxy trust, as resolve builds them
fn sources_over(config: &Config, environment: &BTreeMap<String, String>) -> ReloadBuild {
    let client = proxied_client();
    let cost_map = catalog_service(
        &config.sections.catalog_source,
        Arc::default(),
        Arc::new(NoRuntimeRegistrations),
    );
    let fetch = HttpFetch::new(config.litellm_settings.proxy_trust, environment)
        .expect("the catalog fetch builds");
    reload_sources(ReloadSourceInputs {
        config,
        client: &client,
        cost_map: &cost_map,
        fetch: &Arc::new(fetch),
    })
    .expect("the reload sources build")
}

fn local_build(environment: &BTreeMap<String, String>) -> ReloadBuild {
    sources_over(&local_config(environment), environment)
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

#[tokio::test]
async fn reload_sources_aiohttp_trust_env_uses_environment_proxies() {
    let (trusted_target, trusted_proxy) = observed_route(
        TRUST_ENV_CONFIG,
        "http://PROXY",
        &[
            ("DISABLE_AIOHTTP_TRUST_ENV", "true"),
            ("HTTPS_PROXY", "http://user:secret@proxy.local:99999"),
        ],
    )
    .await;
    assert!(trusted_target.is_none());
    let trusted_request = trusted_proxy.expect("the trust-env proxy receives the request");
    assert!(
        trusted_request.starts_with("GET http://"),
        "{trusted_request}"
    );
    let (default_target, default_proxy) = observed_route(
        CONFIG,
        "http://PROXY",
        &[("DISABLE_AIOHTTP_TRUST_ENV", "true")],
    )
    .await;
    assert!(default_proxy.is_none());
    let direct_request = default_target.expect("the default client goes direct");
    assert_eq!(direct_request, "GET /unreachable HTTP/1.1");
}

#[tokio::test]
async fn reload_sources_invalid_trust_env_proxy_follows_the_config() {
    let (fallback_target, fallback_proxy) =
        observed_route(DISABLE_TRUST_ENV_CONFIG, "PROXY", &[]).await;
    assert!(fallback_proxy.is_none());
    let fallback_request =
        fallback_target.expect("the fallback rejects the scheme-less proxy and goes direct");
    assert_eq!(fallback_request, "GET /unreachable HTTP/1.1");
    let (primary_target, primary_proxy) = observed_route(CONFIG, "PROXY", &[]).await;
    assert!(primary_target.is_none());
    let primary_request =
        primary_proxy.expect("the default client prefixes the scheme and uses the proxy");
    assert!(
        primary_request.starts_with("GET http://"),
        "{primary_request}"
    );
}

#[test]
fn reload_sources_rejects_the_yaml_cost_map_url() {
    let source = concat!(
        "general_settings:\n  master_key: sk-test\n",
        "litellm_settings:\n  model_cost_map_url: https://mirror.example/prices.json\n",
    );
    let result = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source);
    let Err(error) = result else {
        panic!("the config loader must reject the unsupported key");
    };
    let ConfigError::Unsupported { paths } = error else {
        panic!("expected an unsupported key error");
    };
    assert_eq!(
        paths,
        vec!["litellm_settings.model_cost_map_url".to_owned()]
    );
}
