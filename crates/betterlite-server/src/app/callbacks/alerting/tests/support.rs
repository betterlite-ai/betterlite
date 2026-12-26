use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};

use betterlite_auth::auth_cache::gateway_cache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::loader::{ConfigLoader, EnvironmentLookup};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::alert_settings::args::RawAlertingArgs;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::types::ProxyTrust;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::alert_dispatch::destination::{AlertDestination, SLACK_WEBHOOK_URL_ENV};
use betterlite_logging::hanging_requests::clock::Clock;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::source::CatalogStore;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use tokio_util::task::TaskTracker;

use super::super::events::SlackAlertingEvents;
use crate::proxy_logging::state::values::update_values;
use crate::proxy_logging::state::{ProxyLogging, ProxyLoggingParts, ProxyLoggingUpdate};
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::tests::router_from_config;
use crate::router_views::RouterViews;

pub(super) const DEPLOYMENT_ID: &str = "deployment-1";
pub(super) const API_BASE: &str = "https://outage.example/v1";
pub(super) const START_SECONDS: f64 = 1_000.0_f64;

const CONFIG: &str = "
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
      api_base: https://outage.example/v1
    model_info:
      id: deployment-1
";

// The cache clock's seconds as f64 bits, so a test moves the usage cache's time with a store.
pub(super) fn clock_at(seconds: f64) -> Arc<AtomicU64> {
    Arc::new(AtomicU64::new(seconds.to_bits()))
}

// A ProxyLogging that alerts to Slack, whose cache clock reads `seconds`, with extra environment entries.
pub(super) fn logging_at(
    alert_types: Vec<AlertType>,
    environment: &[(&str, &str)],
    seconds: &Arc<AtomicU64>,
) -> Arc<ProxyLogging> {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let client = ProxiedClient::outbound(&policy).unwrap();
    let reader = Arc::clone(seconds);
    let clock: Clock = Arc::new(move || f64::from_bits(reader.load(Ordering::SeqCst)));
    let mut variables = BTreeMap::from([(
        SLACK_WEBHOOK_URL_ENV.to_owned(),
        "http://webhook.test/alerts".to_owned(),
    )]);
    variables.extend(
        environment
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    let lookup: Arc<dyn EnvironmentLookup + Send + Sync> = Arc::new(variables);
    let mut parts = ProxyLoggingParts::new(
        lookup,
        client,
        Arc::clone(&clock),
        TaskTracker::new(),
        Arc::new(CatalogStore::bundled()),
    );
    parts.runtime.alerting = Some(vec![AlertDestination::Slack]);
    parts.runtime.alert_types = alert_types;
    let ordinary = Arc::new(LocalMemoryOps::new(1024_i64, Arc::clone(&clock)).unwrap());
    let key_objects = Arc::new(LocalMemoryOps::new(1024_i64, clock).unwrap());
    let auth_cache = gateway_cache(
        ordinary,
        key_objects,
        None,
        DualCacheSettings {
            default_in_memory_ttl: Some(60.0_f64),
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
            redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
        },
        45.0_f64,
    );
    Arc::new(ProxyLogging::new(Arc::new(auth_cache), false, parts).unwrap())
}

pub(super) fn logging(alert_types: Vec<AlertType>) -> Arc<ProxyLogging> {
    logging_at(alert_types, &[], &clock_at(START_SECONDS))
}

// /config/update on the live ProxyLogging: new alert types and, when given, new alerting_args
pub(super) fn update(
    logging: &ProxyLogging,
    alert_types: Vec<AlertType>,
    alerting_args: Option<RawAlertingArgs>,
) {
    update_values(
        logging,
        ProxyLoggingUpdate {
            alerting: None,
            alerting_threshold: None,
            alert_types: Some(alert_types),
            alerting_args,
            alert_to_webhook_url: None,
            alert_type_config: None,
            redis_cache: None,
        },
    )
    .unwrap();
}

// The alerts waiting in the runtime's Slack queue, as (alert type, text); its flush runs only after the interval.
pub(super) fn queued(logging: &ProxyLogging) -> Vec<(AlertType, String)> {
    let snapshot = logging.slack_alerting().snapshot();
    let queue = snapshot
        .delivery
        .queue
        .queue
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    queue
        .iter()
        .map(|item| (item.alert_type, item.payload.text.clone()))
        .collect()
}

pub(super) fn assert_mentions(text: &str, expected: &[&str]) {
    for part in expected {
        assert!(text.contains(part), "{part} is missing from {text}");
    }
}

pub(super) fn routers() -> Arc<RouterViews> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(CONFIG)
    .unwrap();
    let handle = Arc::new(RouterHandle::new(None));
    assert!(handle.install(router_from_config(&config, false)));
    Arc::new(RouterViews { handle })
}

pub(super) fn no_router() -> Arc<RouterViews> {
    Arc::new(RouterViews {
        handle: Arc::new(RouterHandle::new(None)),
    })
}

// A deployment with fields config.yaml cannot carry yet, added to the installed router's catalog by id.
pub(super) fn add_deployment(routers: &RouterViews, id: &str, litellm_params: JsonObject) {
    let view = routers.current().unwrap();
    let snapshot = view.router.catalog_snapshot();
    let mut catalog = (*snapshot).clone();
    let mut model_info = JsonObject::new();
    model_info.insert("id".to_owned(), Json::Text(id.to_owned()));
    let spec = DeploymentSpec::new(
        "regional".to_owned(),
        litellm_params,
        model_info,
        JsonObject::new(),
        || "unused".to_owned(),
    )
    .unwrap();
    catalog.push(spec);
    *view
        .router
        .catalog
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Arc::new(catalog);
}

pub(super) fn text_params(entries: &[(&str, &str)]) -> JsonObject {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), Json::Text((*value).to_owned())))
        .collect()
}

pub(super) fn events(
    logging: &Arc<ProxyLogging>,
    routers: Arc<RouterViews>,
) -> SlackAlertingEvents {
    SlackAlertingEvents {
        logging: Arc::clone(logging),
        routers,
        catalog: Arc::new(ModelCatalog::default()),
    }
}

pub(super) fn upstream_error(class: fn(Box<ErrorContext>) -> ErrorClass) -> ErrorClass {
    class(Box::new(ErrorContext {
        message: "the upstream call failed".to_owned(),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }))
}
