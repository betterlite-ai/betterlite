use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::alert_settings::types::SlackAlertingArgs;
use betterlite_logging::alert_batching::alert_delivery::WebhookAlertError;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use rust_decimal::Decimal;
use serde::Deserialize;
use tokio_util::task::TaskTracker;

use super::support::Webhook;
use crate::alerting::bindings::ports::BudgetSendError;
use crate::alerting::budget_alerts::{BudgetAlertError, BudgetAlerts, CustomerSpend};
use crate::alerting::runtime::AlertRuntime;
use crate::alerting::runtime::options::RuntimeOptions;
use crate::app::callbacks::alerting::spend::{SpendCache, SpendSender};
use crate::routes::tests::{empty_config, state_for};

#[derive(Debug, Deserialize, PartialEq)]
struct SpendTracked {
    spend: f64,
    max_budget: Option<f64>,
    token: String,
    customer_id: String,
    user_id: Option<String>,
    key_alias: String,
    event_group: String,
    event: String,
    event_message: String,
}

// customer_spend_alert over SpendSender on a runtime whose process environment holds WEBHOOK_URL
fn customer_alerts(webhook_url: &str) -> BudgetAlerts<SpendCache, SpendSender> {
    let state = state_for(&empty_config());
    let environment: Arc<dyn EnvironmentLookup + Send + Sync> = Arc::new(BTreeMap::from([(
        "WEBHOOK_URL".to_owned(),
        webhook_url.to_owned(),
    )]));
    let options = RuntimeOptions::standalone(
        environment,
        state.shared.client.clone(),
        Arc::new(|| 1.0_f64),
        TaskTracker::new(),
        Arc::clone(&state.shared.model_cost),
    );
    let runtime = Arc::new(AlertRuntime::new(options).unwrap());
    BudgetAlerts {
        alerting: Some(vec![AlertDestination::Webhook]),
        alert_types: Vec::new(),
        alerting_args: SlackAlertingArgs::default(),
        cache: SpendCache {
            cache: runtime.snapshot().cache,
        },
        sender: SpendSender { runtime },
    }
}

fn spend() -> CustomerSpend<'static> {
    CustomerSpend {
        token: Some("hashed-token-1"),
        key_alias: Some("ops-key"),
        end_user_id: Some("customer-1"),
        response_cost: Some(Decimal::new(25_i64, 2_u32)),
        max_budget: None,
    }
}

#[tokio::test]
async fn the_customer_spend_alert_posts_the_structured_event_to_webhook_url() {
    let webhook = Webhook::start().await;
    let alerts = customer_alerts(&format!("{}/spend", webhook.base));
    alerts.customer_spend_alert(spend()).await.unwrap();
    let posts = webhook.finish(1_usize).await;
    assert_eq!(posts.len(), 1_usize, "{posts:?}");
    assert_eq!(posts[0].path, "/spend");
    assert_eq!(posts[0].content_type.as_deref(), Some("application/json"));
    let body: SpendTracked = serde_json::from_slice(&posts[0].body).unwrap();
    assert_eq!(
        body,
        SpendTracked {
            spend: 0.25_f64,
            max_budget: None,
            token: "hashed-token-1".to_owned(),
            customer_id: "customer-1".to_owned(),
            user_id: None,
            key_alias: "ops-key".to_owned(),
            event_group: "end_user".to_owned(),
            event: "spend_tracked".to_owned(),
            event_message: "Customer spend tracked. Customer=customer-1, spend=0.25".to_owned(),
        }
    );
}

#[tokio::test]
async fn a_webhook_url_that_is_no_url_fails_the_customer_spend_alert() {
    let alerts = customer_alerts("not a url");
    let sent = alerts.customer_spend_alert(spend()).await;
    assert!(
        matches!(
            sent,
            Err(BudgetAlertError::Webhook(BudgetSendError::Webhook(
                WebhookAlertError::Url(_)
            )))
        ),
        "{sent:?}"
    );
}

#[tokio::test]
async fn an_empty_webhook_url_counts_as_unset() {
    let alerts = customer_alerts("");
    let sent = alerts.customer_spend_alert(spend()).await;
    assert!(
        matches!(
            sent,
            Err(BudgetAlertError::Webhook(
                BudgetSendError::CustomerSpendWebhook
            ))
        ),
        "{sent:?}"
    );
}
