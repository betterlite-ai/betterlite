use super::{
    AccessError, AccessReadError, AccessReads, AccessScope, AccessSettings, McpAccess,
    RegistryReads, ServerAccess,
};
use crate::auth::object_permission_hydration::reads::ObjectPermissionReads;
use crate::ceilings::agent::{AgentCeilings as _, agent_capped_servers};
use crate::ceilings::caller::AgentCallerCeilings as _;
use crate::ceilings::end_user::EndUserCeilings as _;
use crate::ceilings::error::CeilingsError;
use crate::ceilings::org::OrgCeilings as _;
use crate::ceilings::reads::CeilingReads;
use crate::ceilings::user::UserCeilings as _;
use crate::ceilings::{Capped, CeilingSource, Ceilings};
use crate::server_grants::auth::{GrantAuth, GrantAuthError};
use crate::server_grants::error::ServerGrantsError;
use crate::server_grants::{GrantReads, NO_MCP_SERVERS};
use betterlite_auth::admitted_user::DelegatedHuman;
use betterlite_auth::auth_cache::copy::copy_for_cache;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use indexmap::IndexSet;
use std::error::Error as StdError;
use tracing::warn;
mod tests;

#[derive(Debug, thiserror::Error)]
pub(super) enum StepError<Grant: StdError + 'static, Ceiling: StdError + 'static> {
    #[error(transparent)]
    Read(#[from] AccessReadError),
    #[error(transparent)]
    Access(#[from] AccessError),
    #[error(transparent)]
    Auth(#[from] GrantAuthError),
    #[error(transparent)]
    Grant(#[from] ServerGrantsError<Grant>),
    #[error(transparent)]
    Ceiling(#[from] CeilingsError<Ceiling>),
}
pub(super) type StepResult<Value, Grants, Ceilings> = Result<
    Value,
    StepError<
        <<Grants as GrantReads>::Permissions as ObjectPermissionReads>::Error,
        <Ceilings as CeilingReads>::Error,
    >,
>;

pub(super) async fn denied<R>(reads: &R, auth: Option<&UserAPIKeyAuth>) -> ServerAccess
where
    R: AccessReads,
{
    let scoped = reads.key_declares_mcp_scope(auth).await.unwrap_or(false);
    ServerAccess {
        server_ids: Vec::new(),
        scope: if scoped {
            AccessScope::Scoped
        } else {
            AccessScope::Unresolved
        },
    }
}

pub(super) async fn guarded<R, V, G, C, H>(
    access: &McpAccess<R, V, G, C, H>,
    auth: Option<&UserAPIKeyAuth>,
    keyless: bool,
) -> ServerAccess
where
    R: AccessReads,
    V: RegistryReads,
    G: GrantReads,
    C: CeilingReads,
    H: DelegatedHuman,
{
    match resolve(access, auth, keyless).await {
        Ok(result) => result,
        Err(error) => {
            match &error {
                StepError::Grant(ServerGrantsError::Unloadable(_))
                | StepError::Ceiling(CeilingsError::Unloadable(_)) => {
                    warn!("Denying MCP access, entitlement unreadable: {error}")
                }
                StepError::Access(_)
                | StepError::Read(_)
                | StepError::Auth(_)
                | StepError::Grant(_)
                | StepError::Ceiling(_) => warn!("Failed to get allowed MCP servers: {error}"),
            }
            denied(&access.reads, auth).await
        }
    }
}

async fn resolve<R, V, G, C, H>(
    access: &McpAccess<R, V, G, C, H>,
    auth: Option<&UserAPIKeyAuth>,
    keyless: bool,
) -> StepResult<ServerAccess, G, C>
where
    R: AccessReads,
    V: RegistryReads,
    G: GrantReads,
    C: CeilingReads,
    H: DelegatedHuman,
{
    let empty_scope = ServerAccess {
        server_ids: Vec::new(),
        scope: AccessScope::Scoped,
    };
    let Some(base) = key_and_team(access, auth, keyless).await? else {
        return Ok(empty_scope);
    };
    let Some(lower) = end_and_agent(&access.ceilings, &access.settings, auth, base).await? else {
        return Ok(empty_scope);
    };
    let capped = finish(&access.ceilings, auth, lower, keyless).await?;
    let scoped = capped.restricts || access.reads.key_declares_mcp_scope(auth).await?;
    let unique: IndexSet<String> = capped.servers.into_iter().collect();
    Ok(ServerAccess {
        server_ids: unique.into_iter().collect(),
        scope: if scoped {
            AccessScope::Scoped
        } else {
            AccessScope::Unscoped
        },
    })
}

async fn key_and_team<R, V, G, C, H>(
    access: &McpAccess<R, V, G, C, H>,
    auth: Option<&UserAPIKeyAuth>,
    keyless: bool,
) -> StepResult<Option<Capped>, G, C>
where
    R: AccessReads,
    V: RegistryReads,
    G: GrantReads,
    C: CeilingReads,
    H: DelegatedHuman,
{
    let grant_auth = auth
        .map(|caller| GrantAuth::from_auth(&copy_for_cache(caller)))
        .transpose()?;
    let key = access.grants.key_servers(grant_auth.as_ref()).await;
    if key.iter().any(|server| server == NO_MCP_SERVERS) {
        return Ok(None);
    }
    let team = access.grants.team_servers(grant_auth.as_ref()).await?;
    let extras = access
        .grants
        .key_access_group_servers(grant_auth.as_ref())
        .await;
    let has_lower = !key.is_empty()
        || !team.is_empty()
        || !extras.is_empty()
        || access.reads.key_or_team_declares_toolsets(auth).await?;
    let mut servers = key_team(
        key,
        team,
        access.settings.require_key_mcp_access_defined && !keyless,
    );
    servers.extend(extras);
    Ok(Some(Capped {
        servers,
        restricts: has_lower,
    }))
}

async fn finish<C>(
    ceilings: &Ceilings<C>,
    auth: Option<&UserAPIKeyAuth>,
    lower: Capped,
    keyless: bool,
) -> Result<Capped, CeilingsError<C::Error>>
where
    C: CeilingReads,
{
    let caller = ceilings
        .apply_agent_caller_ceiling(lower.servers, auth)
        .await?;
    let source = if keyless {
        CeilingSource::Keyless
    } else {
        CeilingSource::Key
    };
    let user = ceilings
        .apply_user_server_ceiling(caller.servers, auth, source)
        .await?;
    let restricted = lower.restricts || caller.restricts || user.restricts;
    let org = ceilings
        .apply_primary_org_ceiling(user.servers, auth, restricted, source)
        .await?;
    Ok(Capped {
        servers: org.servers,
        restricts: restricted || org.restricts,
    })
}

fn key_team(key: Vec<String>, team: Vec<String>, require_key: bool) -> Vec<String> {
    if team.is_empty() {
        key
    } else if key.is_empty() {
        if require_key { Vec::new() } else { team }
    } else {
        key.into_iter()
            .filter(|server| team.contains(server))
            .collect()
    }
}

async fn end_and_agent<C>(
    ceilings: &Ceilings<C>,
    settings: &AccessSettings,
    auth: Option<&UserAPIKeyAuth>,
    mut allowed: Capped,
) -> Result<Option<Capped>, CeilingsError<C::Error>>
where
    C: CeilingReads,
{
    if auth.is_some_and(|caller| source_identity(caller).end_user_id.is_some()) {
        let end = ceilings.end_user_servers(auth).await?;
        // ast-grep-ignore: no-long-names - the task requires this public setting name
        if end.is_empty() && settings.require_end_user_mcp_access_defined {
            return Ok(None);
        }
        if !end.is_empty() {
            allowed.restricts = true;
            allowed.servers.retain(|server| end.contains(server));
        }
    }
    if auth.is_some_and(|caller| source_identity(caller).agent_id.is_some()) {
        let agent = ceilings.agent_servers(auth, None).await?;
        let groups = ceilings.agent_access_group_ceiling(auth).await?;
        if let Some(capped) = agent_capped_servers(&allowed.servers, &agent, groups.as_deref()) {
            allowed.servers = capped;
            allowed.restricts = true;
        }
    }
    Ok(Some(allowed))
}
