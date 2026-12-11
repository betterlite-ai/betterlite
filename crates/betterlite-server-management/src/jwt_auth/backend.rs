use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_policy::routes::managed_agent_route_allowed;
use betterlite_auth::agent_policy::{ManagedAgentContext, ManagedAgentMode};
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_backend_dispatch::ports::{
    AGENTS_MISSING, AgentIdentity, AuthBackend, AuthError, AuthenticatedKey, RequestContext,
};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_user_lookup::roles::RolePermissions;
use betterlite_auth::jwt_claims::claims::JwtClaims;
use betterlite_auth::jwt_claims::identity::IdentityClaims as _;
use betterlite_auth::jwt_claims::orgs::OrgClaims as _;
use betterlite_auth::jwt_db_teams::ResolvedTeam;
use betterlite_auth::jwt_keys::agent::{AgentLookup, NoRegisteredAgents};
use betterlite_auth::jwt_permissions::role::check_rbac_role;
use betterlite_auth::jwt_permissions::scope::check_scope_based_access;
use betterlite_auth::jwt_provisioning::objects::ObjectRequest;
use betterlite_auth::jwt_provisioning::user_info::{UserInfo, get_user_info};
use betterlite_auth::jwt_role_claims::rbac::{rbac_role, scopes};
use betterlite_auth::jwt_team_authorization::selection::RequestFacts;
use betterlite_auth::jwt_team_selection::agent::resolve_agent_id;
use betterlite_config::sections::auth_user_lookup::RbacRole;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use secrecy::SecretString;

use super::admin::{
    AdminDependencies, AdminInput, AdminTeamAttach, AdminUsers, ClaimIdentitySource, identity_admin,
};
use super::identity::{claim_failure, role_failure, selection_failure};
use super::result::{BuilderResult, user_api_key_auth};
use super::settings::ClaimSettings;
use super::team::{TeamRequest, TeamStage};
use super::verification::Authenticator;

// The identity authorize_jwt resolves before its admin branch, in LiteLLM's read order.
struct PolicyContext {
    scopes: Vec<String>,
    user_id: Option<String>,
    user_email: Option<String>,
    valid_user_email: Option<bool>,
    org_id: Option<String>,
    end_user_id: Option<String>,
    team_id: Option<String>,
    agent_id: Option<String>,
}

// JWTAuthManager.auth_builder behind B875's port: authenticate, managed identity, policy, admin, then the team stage.
pub struct Backend {
    pub settings: Arc<Settings>,
    pub claims: ClaimSettings,
    pub authentication: Arc<dyn Authenticator>,
    pub agents: Option<Arc<dyn AgentIdentity>>,
    pub agent_lookup: Option<Arc<dyn AgentLookup>>,
    pub team: Arc<dyn TeamStage>,
    pub attach: Option<Arc<dyn AdminTeamAttach>>,
    pub users: Option<Arc<dyn AdminUsers>>,
    pub admin_identity: Option<Arc<dyn ClaimIdentitySource>>,
    pub permissions: RolePermissions,
    pub database: bool,
}

#[async_trait]
impl AuthBackend for Backend {
    async fn jwt(
        &self,
        token: SecretString,
        request: RequestContext<'_>,
    ) -> Result<AuthenticatedKey, AuthError> {
        let claims = self.authentication.authenticate(&token).await?;
        let managed = self.resolve_managed(&claims).await?;
        if let Some(agent) = managed.as_ref() {
            self.check_managed(agent, &claims, &request).await?;
            if agent.mode == ManagedAgentMode::Autonomous {
                return authenticated(autonomous_result(&token, &claims, agent));
            }
        }
        let view = self.view(&claims);
        let context = self.policy(&view, managed.as_ref(), &request)?;
        let headers = btree_headers(request.headers);
        let admin = self
            .admin(&claims, &context, &request, &headers, &token)
            .await?;
        if let Some(result) = admin {
            return authenticated(result);
        }
        let result = self
            .team_authorize(&claims, &context, &request, &headers, token, managed)
            .await?;
        authenticated(result)
    }
}

impl Backend {
    fn view<'auth>(&'auth self, claims: &'auth VerifiedClaims) -> JwtClaims<'auth> {
        JwtClaims {
            claims: claims.as_ref().clone(),
            settings: &self.claims.auth,
            trusted_issuers: &self.claims.trusted_issuers,
        }
    }

    async fn resolve_managed(
        &self,
        claims: &VerifiedClaims,
    ) -> Result<Option<ManagedAgentContext>, AuthError> {
        let Some(agents) = self.agents.as_deref() else {
            return Ok(None);
        };
        agents.resolve(claims).await
    }

    // issue validation, route admission and the recorded evidence, then the autonomous early result.
    async fn check_managed(
        &self,
        agent: &ManagedAgentContext,
        claims: &VerifiedClaims,
        request: &RequestContext<'_>,
    ) -> Result<(), AuthError> {
        if !self.authentication.managed_issuer_trusted(claims) {
            return Err(denied(
                403,
                "Managed agents require trusted JWT issuer and audience validation",
            ));
        }
        if !managed_agent_route_allowed(request.route, request.method) {
            return Err(denied(
                403,
                "Agent identities can only access inference and agent discovery routes",
            ));
        }
        let Some(agents) = self.agents.as_deref() else {
            return Err(AuthError::Failure(
                betterlite_auth::auth_backend_dispatch::errors::missing(AGENTS_MISSING),
            ));
        };
        agents.record(agent).await?;
        Ok(())
    }

    // check_rbac_role then the scope mappings: the two policy checks authorize_jwt runs before any identity read.
    fn policy(
        &self,
        view: &JwtClaims<'_>,
        managed: Option<&ManagedAgentContext>,
        request: &RequestContext<'_>,
    ) -> Result<PolicyContext, AuthError> {
        let model = requested_model(request.body);
        let role = match managed {
            Some(_) => None,
            None => rbac_role(view, &self.settings)
                .map_err(|error| AuthError::Failure(role_failure(error)))?,
        };
        check_rbac_role(
            &self.settings,
            &self.permissions,
            role,
            model,
            request.route,
        )?;
        let granted = self.scopes(view)?;
        if self.settings.scopes.enforce_scope_based_access {
            check_scope_based_access(
                self.settings.scopes.scope_mappings.as_deref(),
                &granted,
                model,
            )?;
        }
        identity_context(self, view, managed, role, granted)
    }

    async fn admin(
        &self,
        claims: &VerifiedClaims,
        context: &PolicyContext,
        request: &RequestContext<'_>,
        headers: &BTreeMap<String, String>,
        token: &SecretString,
    ) -> Result<Option<BuilderResult>, AuthError> {
        let deps = AdminDependencies {
            settings: &self.settings,
            attach: self.attach.as_deref(),
            users: self.users.as_deref(),
            identity: self.admin_identity.as_deref(),
            database: self.database,
        };
        let input = AdminInput {
            claims,
            scopes: &context.scopes,
            route: request.route,
            headers,
            token: token.clone(),
            user_id: context.user_id.clone(),
            user_email: context.user_email.clone(),
            org_id: context.org_id.clone(),
            agent_id: context.agent_id.clone(),
            team_id_upsert: Some(self.settings.teams.team_id_upsert),
            provisioning: true,
        };
        identity_admin(input, &deps)
            .await
            .map_err(AuthError::Failure)
    }

    async fn team_authorize(
        &self,
        claims: &VerifiedClaims,
        context: &PolicyContext,
        request: &RequestContext<'_>,
        headers: &BTreeMap<String, String>,
        token: SecretString,
        managed: Option<ManagedAgentContext>,
    ) -> Result<BuilderResult, AuthError> {
        let facts = RequestFacts {
            route: request.route.to_owned(),
            method: request.method.map(str::to_owned),
            headers: headers.clone(),
            requested_model: requested_model(request.body).map(str::to_owned),
        };
        let identity = ObjectRequest {
            user_id: context.user_id.clone(),
            user_email: context.user_email.clone(),
            org_id: context.org_id.clone(),
            end_user_id: context.end_user_id.clone(),
            valid_user_email: context.valid_user_email,
            ..ObjectRequest::default()
        };
        let input = TeamRequest {
            claims: claims.as_ref().clone(),
            identity,
            team: ResolvedTeam {
                team_id: context.team_id.clone(),
                ..ResolvedTeam::default()
            },
            token,
            agent_id: context.agent_id.clone(),
            managed,
            provisioning: Some(self.settings.claims.user_id_upsert),
        };
        self.team
            .authorize(input, &facts)
            .await
            .map_err(AuthError::Failure)
    }

    fn scopes(&self, view: &JwtClaims<'_>) -> Result<Vec<String>, AuthError> {
        let granted =
            scopes(&view.claims).map_err(|error| AuthError::Failure(role_failure(error)))?;
        Ok(granted
            .iter()
            .filter_map(|scope| scope.json.as_str())
            .map(str::to_owned)
            .collect())
    }

    fn agent_lookup(&self) -> &dyn AgentLookup {
        self.agent_lookup.as_deref().unwrap_or(&NoRegisteredAgents)
    }
}

// The ids authorize_jwt reads after the policy checks: object id, user info, org, end user, RBAC overrides and the agent.
fn identity_context(
    backend: &Backend,
    view: &JwtClaims<'_>,
    managed: Option<&ManagedAgentContext>,
    role: Option<RbacRole>,
    granted: Vec<String>,
) -> Result<PolicyContext, AuthError> {
    let object_id = view
        .object_id(None)
        .map_err(|error| AuthError::Failure(claim_failure(error)))?;
    let info = match managed {
        Some(agent) => managed_info(agent),
        None => get_user_info(view).map_err(|error| AuthError::Failure(claim_failure(error)))?,
    };
    let org_id = view
        .org_id(None)
        .map_err(|error| AuthError::Failure(claim_failure(error)))?;
    let end_user_id = view
        .end_user_id(None)
        .map_err(|error| AuthError::Failure(claim_failure(error)))?;
    let (team_id, user_id) = object_identity(role, object_id, info.user_id);
    let agent_id = match managed {
        Some(agent) => Some(agent.agent_id.clone()),
        None => resolve_agent_id(view, backend.agent_lookup())
            .map_err(|error| AuthError::Failure(selection_failure(error)))?,
    };
    Ok(PolicyContext {
        scopes: granted,
        user_id,
        user_email: info.user_email,
        valid_user_email: info.valid_user_email,
        org_id,
        end_user_id,
        team_id,
        agent_id,
    })
}

fn authenticated(result: BuilderResult) -> Result<AuthenticatedKey, AuthError> {
    let user_object = result.user_object.clone();
    let is_proxy_admin = result.is_proxy_admin;
    let token = user_api_key_auth(&result).map_err(AuthError::Failure)?;
    Ok(AuthenticatedKey {
        token,
        user_object,
        is_proxy_admin,
    })
}

fn managed_info(agent: &ManagedAgentContext) -> UserInfo {
    UserInfo {
        user_id: agent.user_id.clone(),
        user_email: None,
        valid_user_email: None,
    }
}

// A team-role token asserts its team id, an internal-user token its user id, and an admin token neither.
fn object_identity(
    role: Option<RbacRole>,
    object_id: Option<String>,
    user_id: Option<String>,
) -> (Option<String>, Option<String>) {
    match (role, object_id) {
        (Some(RbacRole::Team), Some(id)) => (Some(id), user_id),
        (Some(RbacRole::InternalUser), Some(id)) => (None, Some(id)),
        (Some(RbacRole::ProxyAdmin | RbacRole::Team | RbacRole::InternalUser) | None, _) => {
            (None, user_id)
        }
    }
}

fn autonomous_result(
    token: &SecretString,
    claims: &VerifiedClaims,
    agent: &ManagedAgentContext,
) -> BuilderResult {
    BuilderResult {
        is_proxy_admin: false,
        team_id: None,
        team_object: None,
        user_id: None,
        user_email: None,
        user_object: None,
        org_id: None,
        end_user_id: None,
        token: token.clone(),
        team_membership: None,
        claims: claims.as_ref().clone(),
        agent_id: Some(agent.agent_id.clone()),
        managed: Some(agent.clone()),
    }
}

fn requested_model(body: &JsonObject) -> Option<&str> {
    match body.get("model") {
        Some(Json::Text(model)) => Some(model.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn btree_headers(headers: &IndexMap<String, String>) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

fn denied(status: u16, detail: &str) -> AuthError {
    AuthError::Failure(Box::new(AuthFailure::Http {
        detail: detail.to_owned(),
        param: None,
        status_code: status,
        invalid_virtual_key: false,
    }))
}
