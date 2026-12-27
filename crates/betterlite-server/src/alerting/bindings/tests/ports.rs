use std::sync::Arc;

use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;
use rust_decimal::Decimal;

use super::super::install;
use super::super::ports::BudgetSendError;
use super::email::key_created_event;
use super::support::{alert_update, assert_mentions, configure, drain, queued, slot, state_with};
use crate::alerting::budget_alerts::BudgetAlertSender as _;
use crate::app::callbacks::alerting::spend::SpendSender;
use crate::failure_hook::alerts::AlertRequestData;
use crate::failure_hook::ports::{
    AlertLevel, AlertType as HookAlertType, BudgetAlertKind, CallInfo, EntityType, RequestStatus,
};
use crate::proxy_logging::state::values::update_values;
use crate::state::ServerState;

const HANGING_REQUEST: &str = r#"{"model":"gpt-4o","litellm_call_id":"call-1"}"#;

fn installed(alert_types: Vec<AlertType>) -> Arc<ServerState> {
    let state = state_with("");
    configure(&state.shared.proxy_logging, alert_types);
    install(&state).unwrap();
    state
}

fn crossed_user() -> CallInfo {
    CallInfo {
        spend: Decimal::from(100_u32),
        max_budget: Some(Decimal::from(100_u32)),
        soft_budget: None,
        token: None,
        customer_id: None,
        user_id: Some("user-1".to_owned()),
        team_id: None,
        team_alias: None,
        organization_id: None,
        user_email: None,
        key_alias: None,
        projected_exceeded_date: None,
        projected_spend: None,
        event_group: EntityType::User,
        alert_emails: None,
        max_budget_alert_emails: None,
    }
}

fn alert_types_sent(state: &ServerState) -> Vec<AlertType> {
    queued(&state.shared.proxy_logging)
        .into_iter()
        .map(|(alert_type, _text)| alert_type)
        .collect()
}

// the second call finds the SENT marker the first one cached, as LiteLLM's budget_alerts dedupe does
#[tokio::test]
async fn a_budget_alert_reaches_the_webhook_once() {
    let state = installed(vec![AlertType::BudgetAlerts]);
    let alerts = slot(&state).unwrap();
    alerts
        .budget_alerts(BudgetAlertKind::UserBudget, &crossed_user())
        .await;
    alerts
        .budget_alerts(BudgetAlertKind::UserBudget, &crossed_user())
        .await;
    let sent = queued(&state.shared.proxy_logging);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, AlertType::BudgetAlerts);
    assert_mentions(&sent[0].1, &["User Budget: Budget Crossed", "user-1"]);
}

#[tokio::test]
async fn a_failed_tracking_alert_reaches_the_webhook_once() {
    let state = installed(vec![AlertType::FailedTrackingSpend]);
    let alerts = slot(&state).unwrap();
    alerts
        .failed_tracking_alert("the spend write", "gpt-4o")
        .await;
    alerts
        .failed_tracking_alert("the spend write", "gpt-4o")
        .await;
    let sent = queued(&state.shared.proxy_logging);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, AlertType::FailedTrackingSpend);
    assert_mentions(&sent[0].1, &["Failed Tracking Cost for the spend write"]);
}

// update_request_status writes the internal usage cache the hanging check reads, so a finished call never alerts
#[rstest]
#[case::unfinished(false, vec![AlertType::LlmRequestsHanging])]
#[case::finished(true, vec![])]
#[tokio::test]
async fn a_hanging_request_alerts_until_its_status_is_recorded(
    #[case] finished: bool,
    #[case] expected: Vec<AlertType>,
) {
    let state = installed(vec![AlertType::LlmRequestsHanging]);
    let logging = &state.shared.proxy_logging;
    let mut update = alert_update(None, None);
    update.alerting_threshold = Some(0.0_f64);
    update_values(logging, update).unwrap();
    let alerts = slot(&state).unwrap();
    alerts.start_hanging_request_check(Some(serde_json::from_str(HANGING_REQUEST).unwrap()));
    drain(&state).await;
    if finished {
        alerts
            .update_request_status("call-1", RequestStatus::Success)
            .await;
        let status = logging
            .internal_usage_cache()
            .async_get_cache("request_status:call-1", true)
            .await;
        assert_eq!(status, Some(Json::Text("success".to_owned())));
    }
    logging
        .slack_alerting()
        .snapshot()
        .hanging_check
        .send_hanging_alerts()
        .await;
    assert_eq!(alert_types_sent(&state), expected);
}

#[tokio::test]
async fn without_alerting_no_hanging_check_is_started() {
    let state = state_with("");
    install(&state).unwrap();
    let alerts = slot(&state).unwrap();
    alerts.start_hanging_request_check(Some(serde_json::from_str(HANGING_REQUEST).unwrap()));
    assert!(alerts.tasks.is_empty());
}

#[tokio::test]
async fn the_alert_carries_its_level_and_alerting_metadata() {
    let state = installed(vec![AlertType::DbExceptions]);
    let alerts = slot(&state).unwrap();
    let request = AlertRequestData {
        alerting_metadata: serde_json::from_str::<JsonMap>(r#"{"team":"team-a"}"#).unwrap(),
        logging: None,
    };
    alerts
        .alerting_handler(
            "the read failed",
            AlertLevel::Medium,
            HookAlertType::DbExceptions,
            Some(request),
        )
        .await
        .unwrap();
    let sent = queued(&state.shared.proxy_logging);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, AlertType::DbExceptions);
    assert_mentions(
        &sent[0].1,
        &[
            "Level: `Medium`",
            "Message: the read failed",
            "*Alerting Metadata*: \nteam: `team-a`",
        ],
    );
}

#[tokio::test]
async fn the_budget_sender_refuses_the_customer_spend_webhook() {
    let state = state_with("");
    let sender = SpendSender {
        runtime: state.shared.proxy_logging.slack_alerting(),
    };
    let sent = sender.send_webhook_alert(&key_created_event()).await;
    assert!(matches!(sent, Err(BudgetSendError::CustomerSpendWebhook)));
}
