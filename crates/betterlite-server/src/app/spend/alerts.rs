use std::sync::Arc;

use async_trait::async_trait;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::alerting::budget_alerts::{BudgetAlerts, CustomerSpend};
use crate::app::callbacks::alerting::spend::{SpendCache as AlertCache, SpendSender};
use crate::spend::callbacks::ports::CallbackAlerts;

// Customer events go directly to the webhook, without fanning a budget alert out to Slack and email.
#[derive(Serialize)]
struct CustomerEvent<'call> {
    event: &'static str,
    event_group: &'static str,
    event_message: String,
    customer_id: &'call str,
    key_alias: Option<&'call str>,
    token: &'call str,
    #[serde(with = "rust_decimal::serde::arbitrary_precision")]
    spend: Decimal,
    #[serde(with = "rust_decimal::serde::arbitrary_precision_option")]
    max_budget: Option<Decimal>,
    soft_budget: (),
    user_id: (),
    team_id: (),
    team_alias: (),
    organization_id: (),
    user_email: (),
    projected_exceeded_date: (),
    projected_spend: (),
    alert_emails: (),
    max_budget_alert_emails: (),
}

#[async_trait]
impl CallbackAlerts for SpendSender {
    async fn customer_spend(&self, charge: CustomerSpend<'_>) {
        let (Some(token), Some(customer_id), Some(spend)) =
            (charge.token, charge.end_user_id, charge.response_cost)
        else {
            return;
        };
        let snapshot = self.runtime.snapshot();
        let destinations = snapshot.settings.alerting.unwrap_or_default();
        if !destinations.contains(&AlertDestination::Webhook) {
            return;
        }
        let event = CustomerEvent {
            event: "spend_tracked",
            event_group: "end_user",
            event_message: format!("Customer spend tracked. Customer={customer_id}, spend={spend}"),
            customer_id,
            key_alias: charge.key_alias,
            token,
            spend,
            max_budget: charge.max_budget,
            soft_budget: (),
            user_id: (),
            team_id: (),
            team_alias: (),
            organization_id: (),
            user_email: (),
            projected_exceeded_date: (),
            projected_spend: (),
            alert_emails: (),
            max_budget_alert_emails: (),
        };
        if snapshot.delivery.send_webhook_alert(&event).await.is_err() {
            tracing::warn!("customer spend webhook failed");
        }
    }

    async fn failed_tracking(&self, message: &str, model: &str) {
        let live = self.runtime.snapshot();
        let alerts = BudgetAlerts {
            alerting: live.settings.alerting,
            alert_types: live.settings.alert_types,
            alerting_args: live.settings.alerting_args,
            cache: AlertCache { cache: live.cache },
            sender: SpendSender {
                runtime: Arc::clone(&self.runtime),
            },
        };
        if let Err(error) = alerts.failed_tracking_alert(message, model).await {
            tracing::warn!(%error, "failed to send spend tracking alert");
        }
    }
}
