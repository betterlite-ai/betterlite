use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::alert_dispatch::AlertLevel;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use serde::Deserialize as _;
use serde::de::value::{Error as NameError, StrDeserializer};

use super::AlertBindingError;
use crate::failure_hook::ports::{
    AlertLevel as HookLevel, AlertType as HookAlertType, AlertingClient,
};

// both enums spell LiteLLM's AlertType values, so the config name reads straight into the hook's type
pub(super) fn hook_alert_types(
    alert_types: &[AlertType],
) -> Result<Vec<HookAlertType>, AlertBindingError> {
    alert_types
        .iter()
        .map(|alert_type| {
            let name = alert_type.to_string();
            HookAlertType::deserialize(StrDeserializer::<NameError>::new(&name))
                .map_err(|source| AlertBindingError::AlertType { name, source })
        })
        .collect()
}

pub(super) fn alerting_clients(destinations: &[AlertDestination]) -> Vec<AlertingClient> {
    destinations
        .iter()
        .map(|destination| match destination {
            AlertDestination::Slack => AlertingClient::Slack,
            AlertDestination::Email => AlertingClient::Email,
            AlertDestination::MsTeams => AlertingClient::MsTeams,
            AlertDestination::Sentry => AlertingClient::Sentry,
            AlertDestination::Webhook => AlertingClient::Webhook,
        })
        .collect()
}

pub(super) const fn dispatch_level(level: HookLevel) -> AlertLevel {
    match level {
        HookLevel::Low => AlertLevel::Low,
        HookLevel::Medium => AlertLevel::Medium,
        HookLevel::High => AlertLevel::High,
    }
}

pub(super) const fn config_alert_type(alert_type: HookAlertType) -> AlertType {
    match alert_type {
        HookAlertType::LlmExceptions => AlertType::LlmExceptions,
        HookAlertType::LlmTooSlow => AlertType::LlmTooSlow,
        HookAlertType::LlmRequestsHanging => AlertType::LlmRequestsHanging,
        HookAlertType::BudgetAlerts => AlertType::BudgetAlerts,
        HookAlertType::SpendReports => AlertType::SpendReports,
        HookAlertType::FailedTrackingSpend => AlertType::FailedTrackingSpend,
        HookAlertType::UserSpendThresholds => AlertType::UserSpendThresholds,
        HookAlertType::UserSpendAnomalies => AlertType::UserSpendAnomalies,
        HookAlertType::DbExceptions => AlertType::DbExceptions,
        HookAlertType::DailyReports => AlertType::DailyReports,
        HookAlertType::CooldownDeployment => AlertType::CooldownDeployment,
        HookAlertType::NewModelAdded => AlertType::NewModelAdded,
        HookAlertType::ModelDeprecationWarnings => AlertType::ModelDeprecationWarnings,
        HookAlertType::OutageAlerts => AlertType::OutageAlerts,
        HookAlertType::RegionOutageAlerts => AlertType::RegionOutageAlerts,
        HookAlertType::FallbackReports => AlertType::FallbackReports,
        HookAlertType::NewVirtualKeyCreated => AlertType::NewVirtualKeyCreated,
        HookAlertType::VirtualKeyUpdated => AlertType::VirtualKeyUpdated,
        HookAlertType::VirtualKeyDeleted => AlertType::VirtualKeyDeleted,
        HookAlertType::NewTeamCreated => AlertType::NewTeamCreated,
        HookAlertType::TeamUpdated => AlertType::TeamUpdated,
        HookAlertType::TeamDeleted => AlertType::TeamDeleted,
        HookAlertType::NewInternalUserCreated => AlertType::NewInternalUserCreated,
        HookAlertType::InternalUserUpdated => AlertType::InternalUserUpdated,
        HookAlertType::InternalUserDeleted => AlertType::InternalUserDeleted,
        HookAlertType::McpToolDescriptionBlocked => AlertType::McpToolDescriptionBlocked,
        HookAlertType::McpPinnedToolsChanged => AlertType::McpPinnedToolsChanged,
    }
}
