use std::error::Error as StdError;

use betterlite_cache::backend::BackendError;
use betterlite_config::loader::ConfigError;
use betterlite_logging::alert_batching::alert_delivery::WebhookAlertError;
use betterlite_logging::alert_dispatch::SendAlertError;
use betterlite_logging::batch::logger::SettingsError;
use betterlite_logging::budget_email::BudgetEmailError;

// the sink B4024 sends budget alerts through: the webhook env or the attached email port
#[derive(Debug, thiserror::Error)]
pub enum RuntimeSinkError<E>
where
    E: StdError + Send + Sync + 'static,
{
    #[error("no email port is attached to the alert runtime")]
    UnboundEmailPort,
    #[error(transparent)]
    Webhook(#[from] WebhookAlertError<E>),
    #[error(transparent)]
    Email(#[from] BudgetEmailError),
}

#[derive(Debug, thiserror::Error)]
pub enum AlertRuntimeError<E>
where
    E: StdError + Send + Sync + 'static,
{
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    BatchSettings(#[from] SettingsError),
    #[error(transparent)]
    Cache(#[from] BackendError),
    #[error("no email port is attached to the alert runtime")]
    UnboundEmailPort,
    #[error("an email port is already attached to the alert runtime")]
    EmailPortAlreadyAttached,
    #[error(transparent)]
    Send(#[from] SendAlertError<RuntimeSinkError<E>>),
}
