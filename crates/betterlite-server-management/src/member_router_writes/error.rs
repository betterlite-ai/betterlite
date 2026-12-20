use axum::http::StatusCode;
use betterlite_auth::entity_model_access::error::EntityModelAccessError;
use betterlite_auth::membership_load::error::MembershipLoadError;
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::user_repository::RowDecodeError;
use betterlite_router::model_catalog_lookup::error::LookupError;

use crate::model_write_fields::error::{Detail, Rejection};

// LiteLLM raises these strings as an HTTPException detail, so they keep their exact wording
#[derive(Debug, thiserror::Error)]
pub enum MemberRouterError {
    #[error("This team does not allow you to manage your own auto routers.")]
    TeamDenied,
    #[error("Team members can update only their own auto routers.")]
    NotOwner,
    #[error("Team members may change only auto-router configuration.")]
    ForbiddenFields,
    #[error("Team members cannot change model ownership or administrative settings.")]
    Ownership,
    #[error("Team members may manage only complexity auto routers.")]
    NotComplexity,
    #[error("Choose a non-empty auto-router name without wildcards or internal prefixes.")]
    InvalidName,
    #[error("Team members cannot rename an auto router.")]
    Rename,
    #[error("A complexity_router_config is required.")]
    ConfigRequired,
    #[error("Invalid member auto-router configuration at {location}.")]
    InvalidConfig { location: String },
    #[error("Auto-router target '{model}' must be a configured model.")]
    TargetNotConfigured { model: String },
    #[error("This auto router's team is blocked.")]
    TeamBlocked,
    #[error("The auto router's organization is unavailable.")]
    OrganizationUnavailable,
    #[error("The auto router's project is unavailable.")]
    ProjectUnavailable,
    #[error("Cannot verify auto-router model access without a database")]
    NoDatabase,
    #[error("{field} does not have the type this request field accepts")]
    InvalidBody { field: String },
    #[error(transparent)]
    Denied(#[from] EntityModelAccessError),
    #[error("the team membership could not be read")]
    MembershipRead(#[source] MembershipLoadError),
    #[error(transparent)]
    Objects(#[from] ObjectReadError),
    #[error("the model catalog could not be listed")]
    Lookup(#[source] LookupError),
    #[error("the caller could not be copied for the model access checks")]
    Caller(#[source] AuthError),
    #[error("the stored model row could not be read")]
    Row(#[source] serde_json::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum ObjectReadError {
    #[error("the organization row could not be read")]
    Organization(#[source] Box<DbError<RowDecodeError>>),
    #[error("the project row could not be read")]
    Project(#[source] Box<DbError<RowDecodeError>>),
}

impl MemberRouterError {
    #[must_use]
    pub fn invalid(field: &str) -> Self {
        Self::InvalidBody {
            field: field.to_owned(),
        }
    }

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
            Self::TeamDenied
            | Self::NotOwner
            | Self::ForbiddenFields
            | Self::Ownership
            | Self::NotComplexity
            | Self::Rename
            | Self::TeamBlocked
            | Self::OrganizationUnavailable
            | Self::ProjectUnavailable => status(StatusCode::FORBIDDEN),
            Self::InvalidName
            | Self::ConfigRequired
            | Self::InvalidConfig { .. }
            | Self::TargetNotConfigured { .. }
            | Self::InvalidBody { .. } => status(StatusCode::BAD_REQUEST),
            Self::NoDatabase => status(StatusCode::SERVICE_UNAVAILABLE),
            Self::Denied(error) => {
                let denial = error.denial()?;
                Some(Rejection {
                    status: StatusCode::FORBIDDEN,
                    detail: Detail::Proxy(Box::new(denial.as_proxy_exception().clone())),
                })
            }
            Self::MembershipRead(_)
            | Self::Objects(_)
            | Self::Lookup(_)
            | Self::Caller(_)
            | Self::Row(_) => None,
        }
    }
}
