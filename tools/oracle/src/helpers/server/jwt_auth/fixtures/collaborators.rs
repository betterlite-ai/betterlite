use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_end_users::object::{EndUserObjectError, EndUserRequest};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::identity_grants::records::{IdentityLoadError, ResolvedIdentity, UserQuery};
use betterlite_auth::jwt_provisioning::error::ProvisioningError;
use betterlite_auth::jwt_provisioning::objects::{IdentityReader, OrgReader};
use betterlite_auth::jwt_provisioning::ports::EndUserRead;
use betterlite_auth::jwt_team_authorization::selection::RequestFacts;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_server_management::jwt_auth::result::BuilderResult;
use betterlite_server_management::jwt_auth::team::{TeamRequest, TeamStage};
use betterlite_server_management::jwt_auth::verification::Authenticator;
use secrecy::SecretString;

// The ordered effects both adapters record: the scripted verifier, then the identity read.
pub(super) type Effects = Arc<Mutex<Vec<&'static str>>>;

pub(super) struct ScriptedAuthenticator {
    pub(super) claims: VerifiedClaims,
    pub(super) effects: Effects,
}

#[async_trait]
impl Authenticator for ScriptedAuthenticator {
    async fn authenticate(
        &self,
        _token: &SecretString,
    ) -> Result<VerifiedClaims, Box<AuthFailure>> {
        self.effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("authenticate");
        Ok(self.claims.clone())
    }

    fn managed_issuer_trusted(&self, _claims: &VerifiedClaims) -> bool {
        false
    }
}

// auth_builder's team stage with the identity loader swapped for a recorded no-op, so the
// result carries the same fields a verified token gets and the effects stay observable.
pub(super) struct ScriptedTeamStage {
    pub(super) effects: Effects,
}

#[async_trait]
impl TeamStage for ScriptedTeamStage {
    async fn authorize(
        &self,
        input: TeamRequest,
        _request: &RequestFacts,
    ) -> Result<BuilderResult, Box<AuthFailure>> {
        if input.identity.user_id.is_some() {
            self.effects
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push("identity");
        }
        Ok(BuilderResult {
            is_proxy_admin: false,
            team_id: input.team.team_id,
            team_object: None,
            user_id: input.identity.user_id,
            user_email: input.identity.user_email,
            user_object: None,
            org_id: input.identity.org_id,
            end_user_id: input.identity.end_user_id,
            token: input.token,
            team_membership: None,
            claims: input.claims,
            agent_id: input.agent_id,
            managed: input.managed,
        })
    }
}

pub(super) struct ScriptedIdentity {
    pub(super) effects: Effects,
}

#[async_trait]
impl IdentityReader for ScriptedIdentity {
    async fn read_identity(
        &self,
        query: &UserQuery,
        _team_id: Option<&str>,
    ) -> Result<ResolvedIdentity, IdentityLoadError> {
        if query.user_id.is_some() {
            self.effects
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push("identity");
        }
        Ok(ResolvedIdentity {
            user: None,
            membership: None,
            effective_user_id: query.user_id.clone(),
        })
    }
}

pub(super) struct NoOrganizations;

#[async_trait]
impl OrgReader for NoOrganizations {
    async fn by_id(&self, _org_id: &str) -> Result<Option<OrganizationTable>, ProvisioningError> {
        Ok(None)
    }

    async fn by_alias(
        &self,
        _org_alias: &str,
    ) -> Result<Option<OrganizationTable>, ProvisioningError> {
        Ok(None)
    }
}

pub(super) struct NoEndUsers;

#[async_trait]
impl EndUserRead for NoEndUsers {
    async fn get_end_user_object(
        &self,
        _request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserObjectError> {
        Ok(None)
    }
}
