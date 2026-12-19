use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_management::key_limit_policy::request::KeyLimitRequest;
use betterlite_server_management::key_limit_policy::upperbound::{TimeContext, enforce_upperbound};
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_patch_policy::deps::PatchDeps;
use betterlite_server_management::key_patch_policy::validation::validate_update_key_data;

use super::ProductionEffects;
use crate::routes::key_update::support::limit_failure;

#[cfg_attr(test, mutants::skip)]
pub(super) async fn validate(
    effects: &ProductionEffects<'_>,
    data: &mut UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
) -> Result<(), CaughtFailure> {
    let clocks = ResetClocks {
        reset_now: effects.now,
        calendar_now: effects.now,
        calendar_timezone: None,
    };
    let deps = PatchDeps {
        caller: effects.caller,
        auth: effects.auth,
        principal: effects.principal,
        client: effects.prisma,
        checks: effects.checks,
        grants: effects.checks,
        settings: effects.general,
        reset: &effects.state.config.sections.budget_reset,
        clocks,
        timezones: effects.zones,
        llm_router_present: !effects.state.executor.deployments.is_empty(),
    };
    validate_update_key_data(data, existing, &deps).await
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn upperbound(
    effects: &ProductionEffects<'_>,
    data: &UpdateKeyRequest,
) -> Result<(), CaughtFailure> {
    let params = effects
        .state
        .config
        .sections
        .key_limit_policy
        .upperbound_key_generate_params
        .as_ref();
    let time = TimeContext {
        now: effects.now,
        timezone: None,
        database: effects.zones,
    };
    enforce_upperbound(&KeyLimitRequest::from(data), params, false, &time)
        .map(|_values| ())
        .map_err(|error| limit_failure(&error))
}
