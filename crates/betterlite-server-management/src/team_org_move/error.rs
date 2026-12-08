use axum::http::StatusCode;
use betterlite_auth::entity_model_access::error::EntityModelAccessError;
use betterlite_error::proxy_exception::ProxyException;
// ast-grep-ignore: no-long-names
use betterlite_error::proxy_exception::model_access_denied::ModelAccessDeniedProxyException;
use rust_decimal::Decimal;
use thiserror::Error;

use crate::organization_read::error::OrganizationReadError;

// the failures fetch_and_validate_organization raises: local HTTPExceptions, plus the delegated model check and organization read
#[derive(Debug, Error)]
pub enum TeamOrgMoveError {
    #[error("No models configured on proxy")]
    NoLlmRouter,
    #[error("Organization not found, passed organization_id={0}")]
    OrganizationNotFound(String),
    #[error(
        "Cannot move team to organization. Team has access to all proxy models, but the organization does not."
    )]
    AllProxyModelsDenied,
    #[error(
        "Cannot move team to organization. Team has max_budget {team} that is greater than the organization's max_budget {organization}."
    )]
    MaxBudgetExceeded {
        team: Decimal,
        organization: Decimal,
    },
    #[error(
        "Cannot move team to organization. Team has user_id {0:?} that is not a member of the organization."
    )]
    MembersNotInOrganization(Vec<Option<String>>),
    #[error(
        "Cannot move team to organization. Team has tpm_limit {team} that is greater than the organization's tpm_limit {organization}."
    )]
    TpmLimitExceeded { team: i64, organization: i64 },
    #[error(
        "Cannot move team to organization. Team has rpm_limit {team} that is greater than the organization's rpm_limit {organization}."
    )]
    RpmLimitExceeded { team: i64, organization: i64 },
    #[error(transparent)]
    ModelAccess(#[from] EntityModelAccessError),
    #[error(transparent)]
    OrganizationRead(#[from] OrganizationReadError),
}

impl TeamOrgMoveError {
    // the status of the HTTPException LiteLLM raises locally; a delegated ModelAccessDeniedProxyException carries no status_code
    #[must_use]
    pub const fn status_code(&self) -> Option<StatusCode> {
        match self {
            Self::NoLlmRouter => Some(StatusCode::INTERNAL_SERVER_ERROR),
            Self::OrganizationNotFound(_) => Some(StatusCode::NOT_FOUND),
            Self::AllProxyModelsDenied
            | Self::MaxBudgetExceeded { .. }
            | Self::MembersNotInOrganization(_)
            | Self::TpmLimitExceeded { .. }
            | Self::RpmLimitExceeded { .. } => Some(StatusCode::FORBIDDEN),
            Self::ModelAccess(_) | Self::OrganizationRead(_) => None,
        }
    }

    // the {"error": detail} body of a local HTTPException; a delegated exception answers with its own fields instead
    #[must_use]
    pub fn detail(&self) -> Option<String> {
        match self {
            Self::ModelAccess(_) | Self::OrganizationRead(_) => None,
            Self::NoLlmRouter
            | Self::OrganizationNotFound(_)
            | Self::AllProxyModelsDenied
            | Self::MaxBudgetExceeded { .. }
            | Self::MembersNotInOrganization(_)
            | Self::TpmLimitExceeded { .. }
            | Self::RpmLimitExceeded { .. } => Some(self.to_string()),
        }
    }

    // can_org_access_model's ModelAccessDeniedProxyException, for the route to answer in the proxy's error envelope
    #[must_use]
    pub fn proxy_exception(&self) -> Option<&ProxyException> {
        match self {
            Self::ModelAccess(error) => error
                .denial()
                .map(ModelAccessDeniedProxyException::as_proxy_exception),
            Self::NoLlmRouter
            | Self::OrganizationNotFound(_)
            | Self::AllProxyModelsDenied
            | Self::MaxBudgetExceeded { .. }
            | Self::MembersNotInOrganization(_)
            | Self::TpmLimitExceeded { .. }
            | Self::RpmLimitExceeded { .. }
            | Self::OrganizationRead(_) => None,
        }
    }
}
