use async_trait::async_trait;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::budget_email::BudgetEmailError;
use betterlite_logging::budget_email::event::WebhookEvent;

// B4022 sends budget email and B4023 sends the key invitation; B8891 attaches the one value for both
#[async_trait]
pub trait LegacyEmailPort: Send + Sync {
    async fn send_budget_email(
        &self,
        event: &WebhookEvent,
        alert_type: AlertType,
    ) -> Result<(), BudgetEmailError>;

    async fn send_key_created_or_user_invited_email(&self, event: &WebhookEvent) -> bool;
}
