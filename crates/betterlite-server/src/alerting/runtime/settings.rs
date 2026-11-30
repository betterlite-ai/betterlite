use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::alert_settings::types::{
    AlertType, AlertTypeConfig, SlackAlertingArgs,
};
use betterlite_config::sections::alert_settings::webhooks::WebhookUrl;
use betterlite_logging::alert_dispatch::destination::AlertDestination;

use crate::router_views::RouterViews;

// SlackAlerting's fields that update_values changes, as send_alert and the flush owner read them
#[derive(Clone)]
pub struct RuntimeSettings {
    pub alerting: Option<Vec<AlertDestination>>,
    pub alerting_threshold_seconds: f64,
    pub alert_types: Vec<AlertType>,
    pub alerting_args: SlackAlertingArgs,
    pub alert_type_config: BTreeMap<AlertType, AlertTypeConfig>,
    pub alert_to_webhook_url: Option<BTreeMap<AlertType, WebhookUrl>>,
    pub default_webhook_url: Option<WebhookUrl>,
    pub router: Option<Arc<RouterViews>>,
}
