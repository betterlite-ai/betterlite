use betterlite_auth::auth_key_validation::ports::Dependencies;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;

use crate::state::auth_key_validation::Slot;

pub(crate) mod adapters;
mod tests;

// validate_resolved_virtual_key's collaborators: the slot's config-derived settings, the ports no task has wired yet,
// and the user lookup the state built from the configured B735 expiry.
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
        throttle_pct: slot.throttle_pct,
        clock: &ports.clock,
        durations: &ports.durations,
        access: &ports.access,
        prefetch: &ports.prefetch,
        users,
        models: &ports.models,
        zero_cost: &ports.zero_cost,
        spend: &ports.spend,
        members: None,
        alerts: None,
        user_model_budget: &ports.user_budget,
        key_budget: &ports.key_budget,
        end_user_model_budget: &ports.end_user_budget,
        teams: None,
        permissions: None,
        projects: None,
        global_spend: None,
        proxy_alerts: None,
        service: &ports.service,
    }
}
