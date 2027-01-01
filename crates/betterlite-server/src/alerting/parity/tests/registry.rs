use axum::http::{Method, StatusCode};
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::registry::phases::CallbackPhase;
use rstest::rstest;
use tokio::time::sleep;

use super::served::{ANSWER, CHAT_PATH, FLUSH_ROUNDS, HELLO, chat_config, send, served};
use super::support::Webhook;
use crate::alerting::bindings::callback::{LATENCY_CALLBACK_NAME, METRICS_CALLBACK_NAME};
use crate::alerting::bindings::install;
use crate::alerting::bindings::tests::support::configure;
use crate::app::callbacks;
use crate::app::tests::started_state;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

// only slow responses alert, and every served call is slower than a zero second threshold
const SLOW_AT_ZERO: &str =
    "  alerting: [slack]\n  alert_types: [llm_too_slow]\n  alerting_threshold: 0\n";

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

// load_config's update_values adds the latency callback before the Router and the proxy hooks reach the success list, so one slot still alerts on a served call
#[tokio::test]
async fn one_callback_slot_still_sends_the_slow_response_alert() {
    let provider = Webhook::answering(StatusCode::OK, ANSWER).await;
    let alerts = Webhook::start().await;
    let yaml = chat_config(&provider).replace("  alerting: [slack]\n", SLOW_AT_ZERO);
    let url = format!("{}/slow", alerts.base);
    let environment = [
        ("LITELLM_MAX_CALLBACKS", "1"),
        ("SLACK_WEBHOOK_URL", url.as_str()),
    ];
    let served = served(&yaml, &environment).await;
    let answer = send(&served, Method::POST, CHAT_PATH, HELLO).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert!(alerts.arrived(1_usize).await);
    sleep(FLUSH_ROUNDS).await;
    let posts = alerts.finish(1_usize).await;
    assert_eq!(posts.len(), 1_usize, "{posts:?}");
    assert_eq!(posts[0].path, "/slow");
    let text = &posts[0].text;
    assert!(text.starts_with("Alert type: `llm_too_slow`"), "{text}");
    assert!(text.contains("> Alerting threshold: 0.0s`"), "{text}");
    let _provider = provider.finish(1_usize).await;
    served.shutdown().await;
}

// a state no load_config filled gets its alert loggers from bindings::install, which was handed no live registry to add them to
#[tokio::test]
async fn install_on_a_state_no_registry_filled_admits_the_alert_loggers() {
    let state = state_for(&empty_config());
    let logging = &state.shared.proxy_logging;
    configure(logging, vec![AlertType::DailyReports]);
    install(&state).unwrap();
    let loggers = logging.alert_loggers.read().unwrap().clone();
    let names = (
        loggers
            .metrics
            .map(|logger| logger.callback_name().to_owned()),
        loggers
            .latency
            .map(|logger| logger.callback_name().to_owned()),
    );
    assert_eq!(
        names,
        (
            Some(METRICS_CALLBACK_NAME.to_owned()),
            Some(LATENCY_CALLBACK_NAME.to_owned())
        )
    );
    assert_eq!(reached(&state, CallbackPhase::Success), (0_usize, 0_usize));
}
