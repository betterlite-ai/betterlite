use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::alert_settings::types::{
    AlertType, AlertTypeConfig, DEFAULT_ALERT_TYPES, SlackAlertingArgs,
};
use betterlite_config::sections::alert_settings::webhooks::{RawWebhookUrl, WebhookUrl};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::hanging_requests::clock::Clock;
use tokio_util::task::TaskTracker;

use crate::router_views::RouterViews;

// SlackAlerting.__init__'s arguments: ProxyLogging fills them from B4020 and its shared DualCache
pub struct RuntimeOptions {
    pub alerting: Option<Vec<AlertDestination>>,
    pub alerting_threshold_seconds: f64,
    pub alert_types: Vec<AlertType>,
    pub alerting_args: SlackAlertingArgs,
    pub alert_type_config: BTreeMap<AlertType, AlertTypeConfig>,
    pub alert_to_webhook_url: Option<BTreeMap<AlertType, RawWebhookUrl>>,
    pub default_webhook_url: Option<WebhookUrl>,
    pub cache: Option<Arc<DualCache<LocalMemoryOps>>>,
    pub environment: Arc<dyn EnvironmentLookup + Send + Sync>,
    pub client: ProxiedClient,
    pub clock: Clock,
    pub tasks: TaskTracker,
    pub router: Option<Arc<RouterViews>>,
}

const DEFAULT_ALERTING_THRESHOLD_SECONDS: f64 = 300.0;

impl RuntimeOptions {
    // a caller without ProxyLogging's settings: no destinations, DEFAULT_ALERT_TYPES and 300 seconds
    #[must_use]
    pub fn standalone(
        environment: Arc<dyn EnvironmentLookup + Send + Sync>,
        client: ProxiedClient,
        clock: Clock,
        tasks: TaskTracker,
    ) -> Self {
        Self {
            alerting: Some(Vec::new()),
            alerting_threshold_seconds: DEFAULT_ALERTING_THRESHOLD_SECONDS,
            alert_types: DEFAULT_ALERT_TYPES.to_vec(),
            alerting_args: SlackAlertingArgs::default(),
            alert_type_config: BTreeMap::new(),
            alert_to_webhook_url: None,
            default_webhook_url: None,
            cache: None,
            environment,
            client,
            clock,
            tasks,
            router: None,
        }
    }
}
