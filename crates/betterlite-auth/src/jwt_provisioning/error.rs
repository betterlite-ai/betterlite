use std::collections::BTreeMap;

use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use thiserror::Error;

use crate::auth_end_users::object::EndUserObjectError;
use crate::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use crate::auth_org_lookup::error::{OrgLookupError, proxy_exception as org_proxy_exception};
use crate::auth_user_lookup::cache::UserCacheError;
use crate::auth_user_lookup::error::UserLookupError;
use crate::identity_grants::records::IdentityLoadError;
use crate::jwt_claims::claims::ClaimError;
use crate::jwt_role_claims::error::RoleClaimError;
use crate::resolved_key::auth::AuthError as PrincipalError;
use crate::team_budget_admission::error::membership_failure;

// The failures JWT provisioning raises, each translated the way _as_proxy_exception translates the exception it came from.
#[derive(Debug, Error)]
pub enum ProvisioningError {
    #[error(transparent)]
    Claim(#[from] ClaimError),
    #[error(transparent)]
    Role(#[from] RoleClaimError),
    // B879 raised LiteLLM's own org exception, so B757's org translation renders it
    #[error(transparent)]
    Org(#[from] OrgLookupError),
    #[error(transparent)]
    Identity(#[from] IdentityLoadError),
    #[error(transparent)]
    EndUser(#[from] EndUserObjectError),
    // UserAPIKeyAuth(user_role=LitellmUserRoles.PROXY_ADMIN) could not serialize
    #[error(transparent)]
    Principal(#[from] PrincipalError),
    #[error(transparent)]
    Cache(#[from] UserCacheError),
    // a write service's own ProxyException, re-raised exactly as LiteLLM re-raises it
    #[error("{0}")]
    Proxy(Box<ProxyException>),
}

impl ProvisioningError {
    #[must_use]
    pub fn into_proxy_exception(self) -> ProxyException {
        match self {
            Self::Claim(error) => authentication_exception(error.to_string()),
            Self::Role(error) => authentication_exception(error.to_string()),
            Self::Org(error) => org_proxy_exception(&error),
            Self::Identity(error) => identity_exception(&error),
            Self::EndUser(error) => authentication_exception(error.to_string()),
            Self::Principal(error) => authentication_exception(error.to_string()),
            Self::Cache(error) => authentication_exception(error.to_string()),
            Self::Proxy(exception) => *exception,
        }
    }
}

// The 401 auth_error every uncaught non-HTTPException becomes inside user_api_key_auth.
pub(crate) fn authentication_exception(message: String) -> ProxyException {
    as_proxy_exception(&AuthFailure::Other {
        message,
        param: None,
    })
    .exception()
    .clone()
}

// is_database_service_unavailable_error: a prisma outage keeps its 503; everything else is an ordinary auth failure.
fn identity_exception(error: &IdentityLoadError) -> ProxyException {
    match error {
        IdentityLoadError::User(user) => match user.as_ref() {
            // service_unavailable_proxy_exception: type no_db_connection, param "None", code 503.
            UserLookupError::Unavailable(_) => ProxyException::new(ProxyExceptionInit {
                message: user.to_string(),
                error_type: ProxyErrorTypes::NoDbConnection.to_string(),
                param: Some(String::from("None")),
                code: ExceptionCode::Status(503_i64),
                headers: BTreeMap::new(),
                openai_code: None,
                provider_specific_fields: BTreeMap::new(),
            }),
            UserLookupError::NotFound(_)
            | UserLookupError::NoDatabase
            | UserLookupError::UserMissing(_)
            | UserLookupError::PreLookup(_) => authentication_exception(user.to_string()),
        },
        // is_database_service_unavailable_error runs first here as well: a membership outage keeps B1217's 503
        IdentityLoadError::Membership(membership) => {
            as_proxy_exception(&membership_failure(membership))
                .exception()
                .clone()
        }
    }
}
