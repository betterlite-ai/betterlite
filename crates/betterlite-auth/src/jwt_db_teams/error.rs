use betterlite_error::proxy_exception::ProxyException;
use thiserror::Error;

use crate::auth_errors::conversion::{AuthFailure, as_proxy_exception, other_message_exception};
use crate::auth_team_lookup::error::TeamLookupError;
use crate::entity_model_access::error::EntityModelAccessError;
use crate::jwt_team_selection::error::TeamSelectionError;
use crate::membership_load::error::MembershipLoadError;
use crate::team_budget_admission::error::membership_failure;

const FORBIDDEN: u16 = 403;

// The fallbacks' failures: a lookup keeps LiteLLM's HTTP status, and every other plain exception is a 401.
#[derive(Debug, Error)]
pub enum DbTeamsError {
    #[error(transparent)]
    Lookup(Box<TeamLookupError>),
    #[error(transparent)]
    Membership(Box<MembershipLoadError>),
    #[error(transparent)]
    ModelAccess(Box<EntityModelAccessError>),
    #[error(
        "No team you are a member of has access to the requested model: {model}. Check `/models` to see the models available to you."
    )]
    NoMemberTeamForModel { model: String },
    #[error("User is not a member of any team. Add the user to a team via the LiteLLM UI or API.")]
    NotAMemberOfAnyTeam,
}

impl DbTeamsError {
    // B757's public shape: an HTTPException keeps its status, a plain exception becomes an auth error with a 401.
    #[must_use]
    pub fn into_proxy_exception(self) -> ProxyException {
        match self {
            Self::Lookup(error) => TeamSelectionError::Lookup(error).into_proxy_exception(),
            // a membership outage answers B1217's 503, any other membership failure the usual 401
            Self::Membership(error) => as_proxy_exception(&membership_failure(&error))
                .exception()
                .clone(),
            Self::ModelAccess(error) => match error.denial() {
                Some(denial) => denial.as_proxy_exception().clone(),
                None => other_message_exception(&error.to_string()),
            },
            denial @ (Self::NoMemberTeamForModel { .. } | Self::NotAMemberOfAnyTeam) => {
                forbidden_exception(denial.to_string())
            }
        }
    }
}

fn forbidden_exception(message: String) -> ProxyException {
    let failure = AuthFailure::Http {
        detail: message,
        param: None,
        status_code: FORBIDDEN,
        invalid_virtual_key: false,
    };
    as_proxy_exception(&failure).exception().clone()
}
