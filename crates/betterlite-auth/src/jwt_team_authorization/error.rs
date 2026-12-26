use crate::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use crate::jwt_claims::claims::ClaimError;
use crate::jwt_db_teams::error::DbTeamsError;
use crate::jwt_provisioning::error::ProvisioningError;
use crate::jwt_team_selection::error::TeamSelectionError;
use betterlite_error::proxy_exception::ProxyException;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AuthorizationError {
    #[error(transparent)]
    Selection(#[from] TeamSelectionError),
    #[error(transparent)]
    Claims(#[from] ClaimError),
    #[error(transparent)]
    Provisioning(#[from] ProvisioningError),
    #[error(transparent)]
    Fallback(#[from] DbTeamsError),
    #[error("The granting team is not allowed to access this route")]
    GrantRouteDenied,
    #[error(
        "Team '{header_value}' (from x-litellm-team-id header) is not allowed to access route '{route}'."
    )]
    HeaderRouteDenied { header_value: String, route: String },
    #[error("{0}")]
    Managed(Box<ProxyException>),
}
impl AuthorizationError {
    #[must_use]
    pub fn into_proxy_exception(self) -> ProxyException {
        match self {
            Self::Selection(error) => error.into_proxy_exception(),
            Self::Claims(error) => TeamSelectionError::from(error).into_proxy_exception(),
            Self::Provisioning(error) => error.into_proxy_exception(),
            Self::Fallback(error) => error.into_proxy_exception(),
            Self::Managed(error) => *error,
            denial @ (Self::GrantRouteDenied | Self::HeaderRouteDenied { .. }) => {
                as_proxy_exception(&AuthFailure::Http {
                    detail: denial.to_string(),
                    param: None,
                    status_code: 403,
                    invalid_virtual_key: false,
                })
                .exception()
                .clone()
            }
        }
    }
}
