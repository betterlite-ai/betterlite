use std::fmt::Display;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::jwt_claims::claims::{ClaimError, JwtClaims};
use betterlite_auth::jwt_claims::identity::IdentityClaims as _;
use betterlite_auth::jwt_keys::agent::{AgentLookup, NoRegisteredAgents};
use betterlite_auth::jwt_provisioning::error::ProvisioningError;
use betterlite_auth::jwt_provisioning::objects::{
    IdentityReader, ObjectReads, ObjectRequest, OrgReader, get_objects,
};
use betterlite_auth::jwt_provisioning::ports::EndUserRead;
use betterlite_auth::jwt_provisioning::user_info::get_user_info;
use betterlite_auth::jwt_role_claims::{rbac::rbac_role, scopes::scopes};
use betterlite_auth::jwt_team_selection::agent::resolve_agent_id;
use betterlite_auth::jwt_team_selection::error::TeamSelectionError;
use betterlite_config::sections::auth_user_lookup::RbacRole;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_db::identity_rows::user::LiteLLMUserTable;

use super::admin::ClaimIdentitySource;

pub struct ObjectReaders {
    pub orgs: Arc<dyn OrgReader>,
    pub identity: Arc<dyn IdentityReader>,
    pub end_users: Arc<dyn EndUserRead>,
}

#[derive(Clone, Debug, Default)]
pub struct ClaimIdentity {
    pub user_id: Option<String>,
    pub user_object: Option<LiteLLMUserTable>,
    pub agent_id: Option<String>,
}

// _resolve_claim_identity over get_objects' readers and the builder's agent lookup, for an authorize_jwt that provisions nothing
pub struct ClaimReaders {
    pub settings: Arc<Settings>,
    pub readers: ObjectReaders,
    pub agents: Option<Arc<dyn AgentLookup>>,
}

#[async_trait]
impl ClaimIdentitySource for ClaimReaders {
    async fn identity(&self, claims: &VerifiedClaims) -> Result<ClaimIdentity, Box<AuthFailure>> {
        let agents = self.agents.as_deref().unwrap_or(&NoRegisteredAgents);
        resolve_claim_identity(&claims.view(), &self.settings, &self.readers, agents).await
    }
}

pub async fn resolve_claim_identity(
    claims: &JwtClaims<'_>,
    settings: &Settings,
    readers: &ObjectReaders,
    agent_lookup: &dyn AgentLookup,
) -> Result<ClaimIdentity, Box<AuthFailure>> {
    let info = get_user_info(claims).map_err(|error| claim_failure(&error))?;
    let role = rbac_role(claims, settings).map_err(role_failure)?;
    let user_id = match role {
        Some(RbacRole::InternalUser) => claims
            .object_id(None)
            .map_err(|error| claim_failure(&error))?
            .or_else(|| info.user_id.clone()),
        Some(RbacRole::ProxyAdmin | RbacRole::Team) | None => info.user_id.clone(),
    };
    let agent_id = resolve_agent_id(claims, agent_lookup).map_err(selection_failure)?;
    let granted = scopes(&claims.claims).map_err(role_failure)?;
    let is_admin = granted
        .iter()
        .any(|scope| scope.json.as_str() == Some(settings.routes.admin_jwt_scope.as_str()));
    let request = ObjectRequest {
        user_id,
        user_email: info.user_email.clone(),
        valid_user_email: info.valid_user_email,
        user_id_upsert: Some(false),
        org_id: None,
        org_alias: None,
        end_user_id: None,
        team_id: None,
    };
    objects_identity(claims, &request, readers, agent_id, is_admin).await
}

async fn objects_identity(
    claims: &JwtClaims<'_>,
    request: &ObjectRequest,
    readers: &ObjectReaders,
    agent_id: Option<String>,
    is_admin: bool,
) -> Result<ClaimIdentity, Box<AuthFailure>> {
    let user_id = request.user_id.clone();
    let reads = ObjectReads {
        orgs: readers.orgs.as_ref(),
        identity: readers.identity.as_ref(),
        end_users: readers.end_users.as_ref(),
    };
    match get_objects(request, &reads, claims.settings).await {
        Ok(objects) => Ok(ClaimIdentity {
            user_id: if is_admin {
                user_id
            } else {
                objects.effective_user_id
            },
            user_object: objects.user,
            agent_id,
        }),
        Err(ProvisioningError::Identity(error)) if error.proves_user_gone() && is_admin => {
            Ok(ClaimIdentity {
                user_id,
                user_object: None,
                agent_id,
            })
        }
        Err(error) => Err(provisioning_failure(error)),
    }
}

pub(crate) fn claim_failure(error: &ClaimError) -> Box<AuthFailure> {
    Box::new(AuthFailure::Other {
        message: error.to_string(),
        param: None,
    })
}

pub(crate) fn role_failure<E>(error: E) -> Box<AuthFailure>
where
    E: Display,
{
    Box::new(AuthFailure::Other {
        message: error.to_string(),
        param: None,
    })
}

pub(crate) fn selection_failure(error: TeamSelectionError) -> Box<AuthFailure> {
    Box::new(AuthFailure::Proxy {
        exception: error.into_proxy_exception(),
        invalid_virtual_key: false,
    })
}

pub(crate) fn provisioning_failure(error: ProvisioningError) -> Box<AuthFailure> {
    Box::new(AuthFailure::Proxy {
        exception: error.into_proxy_exception(),
        invalid_virtual_key: false,
    })
}
