use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_policy::routes::managed_agent_route_allowed;
use betterlite_auth::agent_policy::{ManagedAgentContext, ManagedAgentMode};
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_backend_dispatch::errors;
use betterlite_auth::auth_backend_dispatch::ports::{
    AGENTS_MISSING, AgentIdentity, AuthBackend, AuthError, AuthenticatedKey, RequestContext,
};
use betterlite_auth::auth_user_lookup::roles::RolePermissions;
use betterlite_auth::jwt_claims::claims::JwtClaims;
use betterlite_auth::jwt_db_teams::ResolvedTeam;
use betterlite_auth::jwt_keys::agent::AgentLookup;
use betterlite_auth::jwt_permissions::role::check_rbac_role;
use betterlite_auth::jwt_permissions::scope::check_scope_based_access;
use betterlite_auth::jwt_provisioning::objects::ObjectRequest;
use betterlite_auth::jwt_role_claims::rbac::{rbac_role, scopes};
use betterlite_auth::jwt_team_authorization::selection::RequestFacts;
use betterlite_config::sections::jwt_settings::Settings;
use secrecy::SecretString;

use self::requests::{
    authenticated, autonomous_result, btree_headers, denied, identity_context, requested_model,
};
use super::admin::{
    AdminDependencies, AdminInput, AdminTeamAttach, AdminUsers, ClaimIdentitySource, identity_admin,
};
use super::identity::role_failure;
use super::result::BuilderResult;
use super::settings::ClaimSettings;
use super::team::{TeamRequest, TeamStage};
use super::verification::Authenticator;

mod requests;

const AGENT_IDENTITY_MISSING: &str = "general_settings.enable_jwt_auth is set with a database but no agent identity implementation was installed";

// The identity authorize_jwt resolves before its admin branch, in LiteLLM's read order.
pub(super) struct PolicyContext {
    pub(super) scopes: Vec<String>,
    pub(super) user_id: Option<String>,
    pub(super) user_email: Option<String>,
    pub(super) valid_user_email: Option<bool>,
    pub(super) org_id: Option<String>,
    pub(super) end_user_id: Option<String>,
    pub(super) team_id: Option<String>,
    pub(super) agent_id: Option<String>,
}

// The policy result and the request parts both later stages read.
struct PostPolicy<'a, 'parts> {
    claims: &'a VerifiedClaims,
    context: PolicyContext,
    request: &'a RequestContext<'parts>,
    headers: BTreeMap<String, String>,
    token: SecretString,
    managed: Option<ManagedAgentContext>,
}

// JWTAuthManager.auth_builder behind B875's port: authenticate, managed identity, policy, then the admin or team result.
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
        let stage = PostPolicy {
            claims: &claims,
            context,
            request: &request,
            headers: btree_headers(request.headers),
            token,
            managed,
        };
        // authorize_jwt never checks admin access for a managed agent, so its admin scope cannot skip the team stage
        if stage.managed.is_none()
            && let Some(result) = self.admin(&stage).await?
        {
            return authenticated(result);
        }
        authenticated(self.team_authorize(stage).await?)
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
            // without a database resolve_managed_agent answers None; with one it must read the store,
            // so a missing port is a named failure rather than every managed agent passing as unmanaged
            if self.database {
                return Err(AuthError::Failure(errors::missing(AGENT_IDENTITY_MISSING)));
            }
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
            return Err(AuthError::Failure(errors::missing(AGENTS_MISSING)));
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

    async fn admin(&self, stage: &PostPolicy<'_, '_>) -> Result<Option<BuilderResult>, AuthError> {
        let input = stage.admin_input(&self.settings);
        identity_admin(input, &self.admin_dependencies())
            .await
            .map_err(AuthError::Failure)
    }

    async fn team_authorize(&self, stage: PostPolicy<'_, '_>) -> Result<BuilderResult, AuthError> {
        let facts = request_facts(stage.request, &stage.headers);
        let input = TeamRequest {
            claims: stage.claims.as_ref().clone(),
            identity: ObjectRequest {
                user_id: stage.context.user_id.clone(),
                user_email: stage.context.user_email.clone(),
                org_id: stage.context.org_id.clone(),
                end_user_id: stage.context.end_user_id.clone(),
                valid_user_email: stage.context.valid_user_email,
                org_alias: None,
                team_id: None,
                user_id_upsert: None,
            },
            team: ResolvedTeam {
                team_id: stage.context.team_id.clone(),
                team: None,
                membership: None,
            },
            token: stage.token,
            agent_id: stage.context.agent_id.clone(),
            managed: stage.managed,
            provisioning: Some(self.settings.claims.user_id_upsert),
        };
        self.team
            .authorize(input, &facts)
            .await
            .map_err(AuthError::Failure)
    }

    fn admin_dependencies(&self) -> AdminDependencies<'_> {
        AdminDependencies {
            settings: &self.settings,
            attach: self.attach.as_deref(),
            users: self.users.as_deref(),
            identity: self.admin_identity.as_deref(),
            database: self.database,
        }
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
}

fn request_facts(request: &RequestContext<'_>, headers: &BTreeMap<String, String>) -> RequestFacts {
    RequestFacts {
        route: request.route.to_owned(),
        method: request.method.map(str::to_owned),
        headers: headers.clone(),
        requested_model: requested_model(request.body).map(str::to_owned),
    }
}

impl PostPolicy<'_, '_> {
    // The admin branch's input, read from the stage the policy checks left behind.
    fn admin_input(&self, settings: &Settings) -> AdminInput<'_> {
        AdminInput {
            claims: self.claims,
            scopes: &self.context.scopes,
            route: self.request.route,
            headers: &self.headers,
            token: self.token.clone(),
            user_id: self.context.user_id.clone(),
            user_email: self.context.user_email.clone(),
            org_id: self.context.org_id.clone(),
            agent_id: self.context.agent_id.clone(),
            team_id_upsert: Some(settings.teams.team_id_upsert),
            provisioning: true,
        }
    }
}
