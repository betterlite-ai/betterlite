use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_backend_dispatch::errors;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::jwt_db_teams::admin::AttachedTeam;
use betterlite_auth::jwt_permissions::admin::{AdminAuthResult, AdminIdentity, check_admin_access};
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use secrecy::{ExposeSecret as _, SecretString};

use super::result::BuilderResult;

const USER_LOOKUP_MISSING: &str = "the JWT admin path needs a user lookup but none was installed";
const IDENTITY_LOADER_MISSING: &str =
    "the JWT admin path needs its claim identity loader but none was installed";

// _attach_team_from_header_for_admin: only an LLM API route honours x-litellm-team-id, and a miss keeps admin access.
#[async_trait]
pub trait AdminTeamAttach: Send + Sync {
    async fn attach(
        &self,
        route: &str,
        headers: &BTreeMap<String, String>,
        team_id_upsert: Option<bool>,
    ) -> Option<AttachedTeam>;
}

// get_user_object for the admin branch: a proved absence answers None, any other failure keeps its typed answer.
#[async_trait]
pub trait AdminUsers: Send + Sync {
    async fn admin_user(
        &self,
        user_id: Option<&str>,
        user_email: Option<&str>,
    ) -> Result<Option<LiteLLMUserTable>, Box<AuthFailure>>;
}

// The provisioning=None branch of the admin result: _resolve_claim_identity only for its user row.
#[async_trait]
pub trait ClaimIdentitySource: Send + Sync {
    async fn user_object(
        &self,
        claims: &VerifiedClaims,
    ) -> Result<Option<LiteLLMUserTable>, Box<AuthFailure>>;
}

pub struct AdminInput<'request> {
    pub claims: &'request VerifiedClaims,
    pub scopes: &'request [String],
    pub route: &'request str,
    pub headers: &'request BTreeMap<String, String>,
    pub token: SecretString,
    pub user_id: Option<String>,
    pub user_email: Option<String>,
    pub org_id: Option<String>,
    pub agent_id: Option<String>,
    pub team_id_upsert: Option<bool>,
    pub provisioning: bool,
}

pub struct AdminDependencies<'deps> {
    pub settings: &'deps Settings,
    pub attach: Option<&'deps dyn AdminTeamAttach>,
    pub users: Option<&'deps dyn AdminUsers>,
    pub identity: Option<&'deps dyn ClaimIdentitySource>,
    pub database: bool,
}

// check_admin_access, then the admin header's team, then the user row the branch attaches.
pub async fn identity_admin(
    input: AdminInput<'_>,
    deps: &AdminDependencies<'_>,
) -> Result<Option<BuilderResult>, Box<AuthFailure>> {
    let identity = AdminIdentity {
        token: input.token.expose_secret(),
        user_id: input.user_id.as_deref(),
        user_email: input.user_email.as_deref(),
        org_id: input.org_id.as_deref(),
        agent_id: input.agent_id.as_deref(),
    };
    let Some(admin) = check_admin_access(
        deps.settings,
        input.scopes,
        input.route,
        &identity,
        Some(input.claims.as_ref()),
    )?
    else {
        return Ok(None);
    };
    let mut result = admin_result(admin);
    if let Some(attach) = deps.attach {
        attach_team(&mut result, attach, &input).await;
    }
    if !input.provisioning {
        let Some(identity) = deps.identity else {
            return Err(errors::missing(IDENTITY_LOADER_MISSING));
        };
        result.user_object = identity.user_object(input.claims).await?;
        return Ok(Some(result));
    }
    if !deps.database {
        return Ok(Some(result));
    }
    let Some(users) = deps.users else {
        return Err(errors::missing(USER_LOOKUP_MISSING));
    };
    result.user_object = users
        .admin_user(result.user_id.as_deref(), result.user_email.as_deref())
        .await?;
    Ok(Some(result))
}

fn admin_result(admin: AdminAuthResult) -> BuilderResult {
    BuilderResult {
        is_proxy_admin: admin.is_proxy_admin,
        team_id: admin.team_id,
        team_object: None,
        user_id: admin.user_id,
        user_email: admin.user_email,
        user_object: None,
        org_id: admin.org_id,
        end_user_id: admin.end_user_id,
        token: admin.token,
        team_membership: None,
        claims: admin.jwt_claims,
        agent_id: admin.agent_id,
        managed: None,
    }
}

async fn attach_team(
    result: &mut BuilderResult,
    attach: &dyn AdminTeamAttach,
    input: &AdminInput<'_>,
) {
    let Some(attached) = attach
        .attach(input.route, input.headers, input.team_id_upsert)
        .await
    else {
        return;
    };
    result.team_id = Some(attached.team_id);
    result.team_object = Some(attached.team);
}
