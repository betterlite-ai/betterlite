pub mod overlay;
pub mod reservation;
pub mod skip;

mod tests;

use std::convert::Infallible;

use betterlite_config::sections::budget_admission_handoff::HandoffFlag;

use crate::resolved_key::auth::UserAPIKeyAuth;

// _noop_none: the gather slot for a fetch the request does not need, so the result tuple keeps its shape
pub const NOOP_NONE: Option<Infallible> = None;

// the three general_settings flags _reserve_budget_after_common_checks reads with `is True`
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    pub disable_budget_reservation: HandoffFlag,
    pub apply_user_budget_to_team_keys: HandoffFlag,
    pub fail_closed_budget_enforcement: HandoffFlag,
}

// user_api_key_auth_obj.end_user_id and .team_id, the two token fields the skip predicate and the planner read
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TokenIdentity {
    pub end_user_id: Option<String>,
    pub team_id: Option<String>,
}

#[must_use]
pub fn token_identity(token: &UserAPIKeyAuth) -> TokenIdentity {
    TokenIdentity {
        end_user_id: token.view.end_user_id.clone(),
        team_id: token.view.token.team_id.clone(),
    }
}
