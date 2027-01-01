use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::registry::phases::{CallbackList, CallbackPhase};
use rstest::rstest;

use super::served::served;
use crate::alerting::bindings::callback::{LATENCY_CALLBACK_NAME, METRICS_CALLBACK_NAME};
use crate::alerting::bindings::tests::support::configure;
use crate::app::callbacks;
use crate::app::tests::started_state;
use crate::routes::tests::empty_config;
use crate::state::ServerState;

const SLACK_ONLY: &str = "general_settings:\n  master_key: sk-parity-master\n  alerting: [slack]\n";

// how many times one dispatch of this phase over the live registry reaches each alert logger, as (metrics, latency)
fn reached(state: &ServerState, phase: CallbackPhase) -> (usize, usize) {
    let names: Vec<String> = state
        .shared
        .callbacks
        .read()
        .unwrap()
        .loggers(phase)
        .iter()
        .map(|logger| logger.callback_name().to_owned())
        .collect();
    let metrics = names
        .iter()
        .filter(|name| name.as_str() == METRICS_CALLBACK_NAME)
        .count();
    let latency = names
        .iter()
        .filter(|name| name.as_str() == LATENCY_CALLBACK_NAME)
        .count();
    (metrics, latency)
}

// update_values adds SlackAlerting to litellm.callbacks only with a digest type, and the latency method to success_callback always
#[rstest]
#[case::daily_reports(vec![AlertType::DailyReports], (1_usize, 1_usize), (1_usize, 0_usize))]
#[case::outage_alerts(vec![AlertType::OutageAlerts], (1_usize, 1_usize), (1_usize, 0_usize))]
#[case::no_digest_type(vec![AlertType::LlmTooSlow], (0_usize, 1_usize), (0_usize, 0_usize))]
#[tokio::test]
async fn startup_puts_the_alert_loggers_in_the_live_registry_once(
    #[case] alert_types: Vec<AlertType>,
    #[case] success: (usize, usize),
    #[case] failure: (usize, usize),
) {
    // application() fills the live registry before callbacks::start installs the loggers, as the server starts
    let state = started_state(&empty_config()).await;
    let logging = &state.shared.proxy_logging;
    configure(logging, alert_types.clone());
    callbacks::start(&state).await.unwrap();
    configure(logging, alert_types);
    assert_eq!(reached(&state, CallbackPhase::Success), success);
    assert_eq!(reached(&state, CallbackPhase::Failure), failure);
}

#[tokio::test]
async fn a_reload_that_turns_slack_on_adds_the_alert_loggers_to_the_live_registry() {
    // application() fills the live registry before callbacks::start installs the loggers, as the server starts
    let state = started_state(&empty_config()).await;
    callbacks::start(&state).await.unwrap();
    assert_eq!(reached(&state, CallbackPhase::Success), (0_usize, 0_usize));
    configure(&state.shared.proxy_logging, vec![AlertType::DailyReports]);
    assert_eq!(reached(&state, CallbackPhase::Success), (1_usize, 1_usize));
}

// load_config's update_values adds the alert callbacks before the Router and the proxy hooks, so two slots per list still hold them
#[tokio::test]
async fn the_alert_callbacks_keep_their_load_config_slots_in_full_lists() {
    let served = served(SLACK_ONLY, &[("LITELLM_MAX_CALLBACKS", "2")]).await;
    let registry = served.state.shared.callbacks.read().unwrap();
    let callbacks: Vec<&str> = registry
        .list_identities(CallbackList::Callbacks)
        .iter()
        .map(|identity| identity.class_name.as_str())
        .collect();
    assert_eq!(callbacks.len(), 2_usize, "{callbacks:?}");
    assert!(callbacks.contains(&METRICS_CALLBACK_NAME), "{callbacks:?}");
    let success: Vec<&str> = registry
        .list_identities(CallbackList::Success)
        .iter()
        .map(|identity| identity.class_name.as_str())
        .collect();
    assert!(success.contains(&LATENCY_CALLBACK_NAME), "{success:?}");
    drop(registry);
    served.shutdown().await;
}
