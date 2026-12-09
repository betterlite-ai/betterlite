use axum::http::StatusCode;
use betterlite_auth::auth_org_lookup::error::OrgLookupError;
use betterlite_auth::auth_team_lookup::error::{Detail as TeamDetail, TeamLookupError};
use betterlite_auth::membership_load::error::MembershipLoadError;
use betterlite_server_management::member_router_writes::error::MemberRouterError;
use betterlite_server_management::model_write_fields::error::{Detail, Rejection};

// auto_router_checks.py raises these strings as an HTTPException detail, so they keep their wording
#[derive(Debug, thiserror::Error)]
pub enum AutoRouterAccessError {
    #[error("Member auto-routers require authenticated team access")]
    MissingIdentity,
    #[error("This auto-router belongs to a different team")]
    ForeignTeam,
    #[error("Cannot verify auto-router model access without a database")]
    DatabaseUnavailable,
    #[error("The auto-router team no longer exists")]
    TeamGone,
    #[error("You are no longer a member of this auto-router's team")]
    MembershipRevoked,
    #[error("The member auto-router configuration is invalid")]
    InvalidConfiguration,
    #[error(transparent)]
    Member(#[from] MemberRouterError),
    #[error(transparent)]
    Team(#[from] TeamLookupError),
    #[error("the auto-router's team membership could not be read")]
    MembershipRead(#[source] MembershipLoadError),
    #[error("the auto-router's organization could not be read")]
    OrganizationRead(#[source] OrgLookupError),
    #[error("the auto-router's project could not be read")]
    ProjectRead(#[source] OrgLookupError),
}

impl AutoRouterAccessError {
    // None is a failed read or a plain Exception in LiteLLM, which escapes as a server error
    #[must_use]
    pub fn rejection(&self) -> Option<Rejection> {
        let message = self.to_string();
        let status = |status: StatusCode| {
            Some(Rejection {
                status,
                detail: Detail::Message(message),
            })
        };
        match self {
            Self::MissingIdentity
            | Self::ForeignTeam
            | Self::TeamGone
            | Self::MembershipRevoked
            | Self::InvalidConfiguration => status(StatusCode::FORBIDDEN),
            Self::DatabaseUnavailable => status(StatusCode::SERVICE_UNAVAILABLE),
            Self::Member(error) => error.rejection(),
            Self::Team(error) => team_rejection(error),
            Self::MembershipRead(_) | Self::OrganizationRead(_) | Self::ProjectRead(_) => None,
        }
    }
}

// get_team_object's HTTPException: its status and detail shape, for every failure but TeamNotFoundError
fn team_rejection(error: &TeamLookupError) -> Option<Rejection> {
    let (status, detail) = error.http()?;
    Some(Rejection {
        status: StatusCode::from_u16(status).ok()?,
        detail: match detail {
            TeamDetail::Error => Detail::Error(error.to_string()),
            TeamDetail::Text => Detail::Message(error.to_string()),
        },
    })
}
