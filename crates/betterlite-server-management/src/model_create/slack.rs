use async_trait::async_trait;
use betterlite_models::model_registration::JsonObject;

// The three arguments slack_alerting_instance.model_added_alert takes once the row is saved.
pub struct AddedAlert<'alert> {
    pub model_name: &'alert str,
    pub litellm_model_name: &'alert str,
    pub model_info: &'alert JsonObject,
}

#[derive(Debug, thiserror::Error)]
pub enum SlackAlertError {
    #[error("the Slack alert was not delivered")]
    NotDelivered,
}

// proxy_logging_obj.slack_alerting_instance, behind a port: a failed alert is swallowed by add_new_model's inner try.
#[async_trait]
pub trait ModelAddedAlerts: Send + Sync {
    async fn model_added_alert(&self, alert: &AddedAlert<'_>) -> Result<(), SlackAlertError>;
}

// ServerState mounts no Slack alerting instance yet, so a configured slack target sends nothing.
pub struct NoSlackAlerts;

#[async_trait]
impl ModelAddedAlerts for NoSlackAlerts {
    #[cfg_attr(test, mutants::skip)]
    async fn model_added_alert(&self, _alert: &AddedAlert<'_>) -> Result<(), SlackAlertError> {
        Ok(())
    }
}
