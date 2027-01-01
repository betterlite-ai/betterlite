use std::collections::BTreeMap;

use betterlite_logging::alert_batching::alert_delivery::WebhookAlertError;
use betterlite_logging::budget_email::event::WebhookEvent;
use betterlite_logging::http_analytics_loggers::delivery::Delivery;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use serde::Serialize;

use super::AlertRuntime;

// WebhookEvent.model_dump_json at the pin: the budget webhook body, with pydantic's float fields as numbers
#[derive(Serialize)]
pub(crate) struct BudgetWebhookAlert<'event> {
    #[serde(with = "rust_decimal::serde::arbitrary_precision")]
    spend: Decimal,
    #[serde(with = "rust_decimal::serde::arbitrary_precision_option")]
    max_budget: Option<Decimal>,
    #[serde(with = "rust_decimal::serde::arbitrary_precision_option")]
    soft_budget: Option<Decimal>,
    token: Option<String>,
    customer_id: Option<&'event str>,
    user_id: Option<&'event str>,
    team_id: Option<&'event str>,
    team_alias: Option<&'event str>,
    organization_id: Option<&'event str>,
    user_email: Option<&'event str>,
    key_alias: Option<&'event str>,
    projected_exceeded_date: Option<&'event str>,
    #[serde(with = "rust_decimal::serde::arbitrary_precision_option")]
    projected_spend: Option<Decimal>,
    event_group: String,
    alert_emails: Option<&'event Vec<String>>,
    max_budget_alert_emails: Option<&'event BTreeMap<String, Vec<String>>>,
    event: String,
    event_message: &'event str,
}

impl<'event> BudgetWebhookAlert<'event> {
    pub(crate) fn from_event(event: &'event WebhookEvent) -> Self {
        Self {
            spend: event.spend,
            max_budget: event.max_budget,
            soft_budget: event.soft_budget,
            token: event
                .token
                .as_ref()
                .map(|token| token.expose_secret().to_owned()),
            customer_id: event.customer_id.as_deref(),
            user_id: event.user_id.as_deref(),
            team_id: event.team_id.as_deref(),
            team_alias: event.team_alias.as_deref(),
            organization_id: event.organization_id.as_deref(),
            user_email: event.user_email.as_deref(),
            key_alias: event.key_alias.as_deref(),
            projected_exceeded_date: event.projected_exceeded_date.as_deref(),
            projected_spend: event.projected_spend,
            event_group: event.event_group.to_string(),
            alert_emails: event.alert_emails.as_ref(),
            max_budget_alert_emails: event.max_budget_alert_emails.as_ref(),
            event: event.event.to_string(),
            event_message: &event.event_message,
        }
    }
}

impl<D> AlertRuntime<D>
where
    D: Delivery + 'static,
{
    // SlackAlerting.send_webhook_alert: the event's model_dump_json posted to the runtime's WEBHOOK_URL
    pub async fn send_webhook_event(
        &self,
        event: &WebhookEvent,
    ) -> Result<bool, WebhookAlertError<D::Error>> {
        self.inner
            .delivery
            .send_webhook_alert(&BudgetWebhookAlert::from_event(event))
            .await
    }
}
