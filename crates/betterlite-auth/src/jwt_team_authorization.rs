use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_team_authorization::Settings as AuthorizationSettings;
use betterlite_paths::paths::Document;
use secrecy::SecretString;

use crate::agent_policy::ManagedAgentContext;
use crate::auth_identity::roles::is_user_proxy_admin;
use crate::jwt_claims::claims::JwtClaims;
use crate::jwt_claims::settings::JwtAuthSettings;
use crate::jwt_db_teams::ResolvedTeam;
use crate::jwt_provisioning::objects::{ObjectReads, ObjectRequest, Objects, get_objects};
use crate::jwt_provisioning::sync::{SyncContext, sync_user_role_and_teams};
use crate::jwt_provisioning::team_mapping::map_user_to_teams;
use crate::jwt_team_selection::candidates::CandidateContext;
use crate::jwt_team_selection::object::{ObjectPolicy, validate_object_id};
use crate::membership_load::MembershipLookup;

pub mod error;
mod fallback;
pub mod managed;
pub mod selection;
mod tests;

use self::error::AuthorizationError;
use self::managed::ManagedAgentTeam;
use self::selection::{RequestFacts, select};

#[derive(Clone, Debug)]
pub struct AuthorizationInput {
    pub claims: Document,
    pub identity: ObjectRequest,
    pub team: ResolvedTeam,
    pub provisioning: Option<bool>,
    pub token: SecretString,
    pub agent_id: Option<String>,
    pub managed: Option<ManagedAgentContext>,
}

pub struct Dependencies<'deps> {
    pub settings: &'deps Settings,
    pub policy: AuthorizationSettings,
    pub claim_settings: &'deps JwtAuthSettings,
    pub trusted_issuers: &'deps [String],
    pub candidates: CandidateContext<'deps>,
    pub memberships: &'deps MembershipLookup,
    pub reads: ObjectReads<'deps>,
    pub sync: SyncContext<'deps>,
    pub managed: &'deps dyn ManagedAgentTeam,
}

#[derive(Clone, Debug)]
pub struct Authorization {
    pub team: ResolvedTeam,
    pub objects: Objects,
    pub user_email: Option<String>,
    pub org_id: Option<String>,
    pub end_user_id: Option<String>,
    pub token: SecretString,
    pub claims: Document,
    pub agent_id: Option<String>,
    pub managed: Option<ManagedAgentContext>,
    pub is_proxy_admin: bool,
}

pub async fn authorize(
    input: &AuthorizationInput,
    request: &RequestFacts,
    deps: &Dependencies<'_>,
) -> Result<Authorization, AuthorizationError> {
    let claims = JwtClaims {
        claims: input.claims.clone(),
        settings: deps.claim_settings,
        trusted_issuers: deps.trusted_issuers,
    };
    let mut selected = select(input, request, &claims, deps).await?;
    let provisioning = input.provisioning.filter(|_| input.managed.is_none());
    let object_request = selected.object_request(input, &claims, provisioning)?;
    let mut objects = get_objects(&object_request, &deps.reads, deps.claim_settings).await?;
    if provisioning.is_some() {
        sync_user_role_and_teams(&claims, &deps.sync, &mut objects.user).await?;
    }
    fallback::authorize_fallback(&mut selected, &mut objects, request, deps).await?;
    if provisioning.is_some() {
        map_user_to_teams(
            objects.user.as_ref(),
            selected.team.team.as_ref(),
            deps.sync.writes,
        )
        .await?;
    }
    validate_object_id(
        objects.effective_user_id.as_deref(),
        selected.team.team_id.as_deref(),
        ObjectPolicy {
            enforce_rbac: deps.policy.enforce_rbac,
            is_proxy_admin: false,
        },
    )?;
    selected.team.membership = objects.membership.clone();
    Ok(finish(input, selected.team, objects))
}

fn finish(input: &AuthorizationInput, team: ResolvedTeam, objects: Objects) -> Authorization {
    let user_email = objects
        .user
        .as_ref()
        .and_then(|user| user.user_email.clone())
        .filter(|email| !email.is_empty())
        .or_else(|| input.identity.user_email.clone());
    let org_id = objects
        .organization
        .as_ref()
        .map(|org| org.organization_id.clone())
        .or_else(|| input.identity.org_id.clone());
    let is_proxy_admin = input.managed.is_none() && is_user_proxy_admin(objects.user.as_ref());
    Authorization {
        team,
        objects,
        user_email,
        org_id,
        end_user_id: input.identity.end_user_id.clone(),
        token: input.token.clone(),
        claims: input.claims.clone(),
        agent_id: input.agent_id.clone(),
        managed: input.managed.clone(),
        is_proxy_admin,
    }
}
