use std::sync::Arc;

use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::registry::phases::CallbackPhase;
use rstest::rstest;

use crate::alerting::bindings::callback::{LATENCY_CALLBACK_NAME, METRICS_CALLBACK_NAME};
use crate::alerting::bindings::install;
use crate::alerting::bindings::tests::support::configure;
use crate::app::callbacks;
use crate::app::tests::started_state;
use crate::proxy_logging::state::alerts::attach_alert_registry;
use crate::proxy_router::tests::router_from_config;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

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

// application() fills the live registry first and app::start installs the loggers after it, as the server starts
async fn started() -> Arc<ServerState> {
    let config = empty_config();
    let state = started_state(&config).await;
    assert!(
        state
            .shared
            .router
            .install(router_from_config(&config, false))
    );
    state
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
    let state = started().await;
    let logging = &state.shared.proxy_logging;
    configure(logging, alert_types.clone());
    callbacks::start(&state).await.unwrap();
    configure(logging, alert_types);
    assert_eq!(reached(&state, CallbackPhase::Success), success);
    assert_eq!(reached(&state, CallbackPhase::Failure), failure);
}

#[tokio::test]
async fn a_reload_that_turns_slack_on_adds_the_alert_loggers_to_the_live_registry() {
    let state = started().await;
    callbacks::start(&state).await.unwrap();
    assert_eq!(reached(&state, CallbackPhase::Success), (0_usize, 0_usize));
    configure(&state.shared.proxy_logging, vec![AlertType::DailyReports]);
    assert_eq!(reached(&state, CallbackPhase::Success), (1_usize, 1_usize));
}

#[tokio::test]
async fn loggers_installed_before_the_registry_join_it_when_it_is_attached() {
    let state = state_for(&empty_config());
    let logging = &state.shared.proxy_logging;
    configure(logging, vec![AlertType::DailyReports]);
    install(&state).unwrap();
    assert_eq!(reached(&state, CallbackPhase::Success), (0_usize, 0_usize));
    attach_alert_registry(logging, Arc::clone(&state.shared.callbacks));
    assert_eq!(reached(&state, CallbackPhase::Success), (1_usize, 1_usize));
}
