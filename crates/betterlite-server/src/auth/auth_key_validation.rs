use betterlite_auth::auth_key_validation::ports::Dependencies;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_config::sections::budget_primitives::parse_throttle_pct;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;

use crate::state::auth_key_validation::Slot;

pub(crate) mod adapters;
mod tests;

// Compose validation dependencies from configured state, stage ports and user lookup.
pub(crate) fn dependencies<'deps>(
    slot: &'deps Slot,
    ports: &'deps adapters::Ports,
    users: Option<&'deps UserLookup>,
) -> Dependencies<'deps> {
    Dependencies {
        has_database: slot.has_database,
        has_router: slot.has_router,
        global_max_budget: slot.global_max_budget,
        minimum_custom_key_length: slot.minimum_custom_key_length,
        admin_name: LITELLM_PROXY_ADMIN_NAME,
        global_alert_emails: slot.global_alert_emails.as_ref(),
        alert_fraction: slot.alert_fraction,
        // budget_throttle_percentage reads the module attribute per request, which a stored row sets
        throttle_pct: slot.overrides.current(
            "budget_exceeded_throttle_percentage",
            &slot.throttle_pct,
            |value| parse_throttle_pct(value, &slot.environment),
        ),
        clock: &ports.clock,
        durations: &ports.durations,
        access: None,
        prefetch: &ports.prefetch,
        users,
        models: &ports.models,
        zero_cost: &ports.zero_cost,
        spend: &ports.spend,
        members: None,
        alerts: None,
        user_model_budget: None,
        key_budget: None,
        end_user_model_budget: Some(slot.end_user_limiter.as_ref()),
        teams: None,
        permissions: None,
        projects: None,
        global_spend: None,
        proxy_alerts: None,
        service: &ports.service,
    }
}
