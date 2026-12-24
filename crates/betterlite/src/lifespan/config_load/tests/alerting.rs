use std::sync::Arc;

use betterlite_config::sections::alert_settings::types::{
    AlertType, DEFAULT_ALERT_TYPES, DEFAULT_DAILY_REPORT_FREQUENCY,
};
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_server::proxy_logging::testing::proxy_logging;

use super::super::alerting::apply_alerting;
use super::super::error::ConfigLoadError;
use crate::lifespan::router_boot::tests::support::{config_from, inject, list, object, text};

const ALERTING_CONFIG: &str = "model_list: []\ngeneral_settings:\n  alerting:\n    - slack\n    - webhook\n  alerting_threshold: 300\n  alert_types:\n    - budget_alerts\n  alerting_args:\n    daily_report_frequency: 120\n  alert_to_webhook_url:\n    budget_alerts: https://example.test/hook\n";

#[tokio::test]
async fn an_alerting_block_reaches_proxy_logging() {
    let config = config_from(ALERTING_CONFIG);
    let logging = proxy_logging().expect("the harness builds").logging;
    apply_alerting(&config, Arc::clone(&logging)).expect("the alerting block applies");
    assert_eq!(
        logging.alerting(),
        Some(vec![AlertDestination::Slack, AlertDestination::Webhook])
    );
    assert_eq!(logging.alert_types(), vec![AlertType::BudgetAlerts]);
    assert_eq!(logging.alerting_args().daily_report_frequency, 120);
    let snapshot = logging.slack_alerting().snapshot();
    assert_eq!(
        snapshot.settings.alerting_threshold_seconds.to_bits(),
        300.0_f64.to_bits()
    );
    assert!(
        snapshot
            .settings
            .alert_to_webhook_url
            .as_ref()
            .is_some_and(|webhooks| webhooks.contains_key(&AlertType::BudgetAlerts))
    );
}

#[tokio::test]
async fn a_config_without_general_settings_leaves_proxy_logging_alone() {
    let config = config_from("model_list: []\n");
    let logging = proxy_logging().expect("the harness builds").logging;
    apply_alerting(&config, Arc::clone(&logging)).expect("nothing is configured so nothing fails");
    assert!(logging.alerting().is_none());
    assert_eq!(logging.alert_types(), DEFAULT_ALERT_TYPES.to_vec());
    assert_eq!(
        logging.alerting_args().daily_report_frequency,
        DEFAULT_DAILY_REPORT_FREQUENCY
    );
}

#[tokio::test]
async fn a_non_mapping_general_settings_is_refused() {
    let mut config = config_from("model_list: []\n");
    inject(&mut config, "general_settings", text("not-a-mapping"));
    let logging = proxy_logging().expect("the harness builds").logging;
    let error = apply_alerting(&config, logging).expect_err("the block is refused");
    assert!(matches!(&error, ConfigLoadError::ConfigBoot(_)));
    assert_eq!(
        error.to_string(),
        "config field 'general_settings' must be a mapping"
    );
}

#[tokio::test]
async fn a_malformed_alerting_threshold_stops_the_step() {
    let mut config = config_from("model_list: []\n");
    inject(
        &mut config,
        "general_settings",
        object(vec![
            ("alerting", list(vec![text("slack")])),
            ("alerting_threshold", text("soon")),
        ]),
    );
    let logging = proxy_logging().expect("the harness builds").logging;
    let error = apply_alerting(&config, logging).expect_err("the threshold is refused");
    assert!(matches!(&error, ConfigLoadError::ConfigBoot(_)));
    assert_eq!(
        error.to_string(),
        "reading general_settings.alerting_threshold failed"
    );
}
