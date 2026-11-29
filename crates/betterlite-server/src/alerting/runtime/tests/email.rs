use std::sync::Arc;

use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::alert_dispatch::{Alert, AlertLevel, SendAlertError};
use indexmap::IndexMap;

use super::support::{FakeDelivery, FakeEmailPort, Fixture, budget_event};
use crate::alerting::runtime::AlertRuntime;
use crate::alerting::runtime::error::{AlertRuntimeError, RuntimeSinkError};

fn budget_email_runtime(fixture: &Fixture) -> AlertRuntime<FakeDelivery> {
    fixture.with_options(FakeDelivery::answering(200), |options| {
        options.alerting = Some(vec![AlertDestination::Email]);
    })
}

#[tokio::test]
async fn an_unattached_port_fails_the_budget_email_with_a_typed_error() {
    let fixture = Fixture::new(&[]);
    let runtime = budget_email_runtime(&fixture);
    let event = budget_event();
    let metadata = IndexMap::new();
    let kwargs = IndexMap::new();
    let alert = Alert {
        message: "budget crossed",
        level: AlertLevel::Low,
        alert_type: AlertType::BudgetAlerts,
        alerting_metadata: &metadata,
        user_info: Some(&event),
        request_model: None,
        api_base: None,
        kwargs: &kwargs,
    };
    let result = runtime.send_alert(alert).await;
    assert!(matches!(
        result,
        Err(AlertRuntimeError::Send(SendAlertError::Budget(
            RuntimeSinkError::UnboundEmailPort
        )))
    ));
}

#[tokio::test]
async fn an_unattached_port_fails_the_key_invitation_with_a_typed_error() {
    let fixture = Fixture::new(&[]);
    let runtime = budget_email_runtime(&fixture);
    let event = budget_event();
    let result = runtime.send_key_created_or_user_invited_email(&event).await;
    assert!(matches!(result, Err(AlertRuntimeError::UnboundEmailPort)));
}

#[tokio::test]
async fn an_attached_port_sends_budget_and_invitation_emails() {
    let fixture = Fixture::new(&[]);
    let runtime = budget_email_runtime(&fixture);
    let port = Arc::new(FakeEmailPort::default());
    runtime
        .attach_email_port(port.clone())
        .expect("the first attach succeeds");
    let event = budget_event();
    let metadata = IndexMap::new();
    let kwargs = IndexMap::new();
    let alert = Alert {
        message: "budget crossed",
        level: AlertLevel::Low,
        alert_type: AlertType::BudgetAlerts,
        alerting_metadata: &metadata,
        user_info: Some(&event),
        request_model: None,
        api_base: None,
        kwargs: &kwargs,
    };
    runtime
        .send_alert(alert)
        .await
        .expect("the attached port sends the budget email");
    let budget = port.budget_sends();
    assert_eq!(budget.len(), 1);
    assert_eq!(budget[0].1, AlertType::BudgetAlerts);
    assert_eq!(budget[0].0.user_id.as_deref(), Some("user-1"));
    let sent = runtime
        .send_key_created_or_user_invited_email(&event)
        .await
        .expect("the attached port sends the invitation");
    assert!(sent);
    assert_eq!(port.invitation_sends().len(), 1);
}

#[tokio::test]
async fn a_second_attach_is_rejected() {
    let fixture = Fixture::new(&[]);
    let runtime = budget_email_runtime(&fixture);
    runtime
        .attach_email_port(Arc::new(FakeEmailPort::default()))
        .expect("the first attach succeeds");
    let second = runtime.attach_email_port(Arc::new(FakeEmailPort::default()));
    assert!(matches!(
        second,
        Err(AlertRuntimeError::EmailPortAlreadyAttached)
    ));
}
