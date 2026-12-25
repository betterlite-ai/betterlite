#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_db::ptu::rollup::alert::OperatorAlert as _;

use crate::alerting::bindings::install;
use crate::alerting::bindings::tests::support::{configure, queued};
use crate::routes::tests::{empty_config, state_for};
use crate::spend::capture_rate::CaptureRateAlert as _;
use crate::state::ServerState;
use crate::state::auth_key_lookup::failure_hook::DbFailureAlerts;

const CAPTURE_MESSAGE: &str = "Spend capture rate for openai is below the threshold";
const PTU_MESSAGE: &str = "PTU flat-cost rollup for 2026-02-28: 1 of 2 team charges failed";

// the slot install fills over unset alerting, then refilled by the update that turns Slack on for failed_tracking_spend
fn refilled_state() -> Arc<ServerState> {
    let state = state_for(&empty_config());
    install(&state).unwrap();
    configure(
        &state.shared.proxy_logging,
        vec![AlertType::FailedTrackingSpend],
    );
    state
}

fn assert_sent(state: &ServerState, message: &str) {
    let sent = queued(&state.shared.proxy_logging);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].0, AlertType::FailedTrackingSpend);
    assert!(sent[0].1.contains(message), "{}", sent[0].1);
}

#[tokio::test]
async fn job_alerts_an_empty_slot_answers_ok_for_both_alerts() {
    let alerts = DbFailureAlerts::default();

    alerts.alert(CAPTURE_MESSAGE).await.unwrap();
    alerts.send(PTU_MESSAGE).await.unwrap();
}

#[tokio::test]
async fn job_alerts_a_capture_rate_alert_reaches_the_refilled_slot() {
    let state = refilled_state();

    state
        .shared
        .failure_alerts
        .alert(CAPTURE_MESSAGE)
        .await
        .unwrap();

    assert_sent(&state, CAPTURE_MESSAGE);
}

#[tokio::test]
async fn job_alerts_a_ptu_alert_reaches_the_refilled_slot() {
    let state = refilled_state();

    state.shared.failure_alerts.send(PTU_MESSAGE).await.unwrap();

    assert_sent(&state, PTU_MESSAGE);
}

#[tokio::test]
async fn job_alerts_unset_alerting_sends_nothing() {
    let state = state_for(&empty_config());
    install(&state).unwrap();

    state
        .shared
        .failure_alerts
        .alert(CAPTURE_MESSAGE)
        .await
        .unwrap();

    assert!(queued(&state.shared.proxy_logging).is_empty());
}
