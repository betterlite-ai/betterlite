use super::attribution::attributing_source;
use super::{
    AccessError, AccessReads, AccessScope, McpAccess, RegistryReads, ServerAccess, SourceGrant,
    SourceTeam, TeamRpmLimits, ToolsetScope, managed_agents, roster, rpm_limits, server_access,
};
use crate::ceilings::reads::CeilingReads;
use crate::server_grants::GrantReads;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::admitted_user::DelegatedHuman;
use betterlite_auth::identity::{AgentIdentityFailure, FailureCode};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::{
    billed_auth, scoped_source_auth, source_identity, with_explicit_grants_only,
};
use indexmap::IndexSet;
use std::collections::BTreeSet;
use std::mem::take;
use tracing::warn;

impl<R: AccessReads, V: RegistryReads, G: GrantReads, C: CeilingReads, H: DelegatedHuman>
    McpAccess<R, V, G, C, H>
{
    pub async fn allowed_servers(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        keyless_source: bool,
    ) -> Result<Vec<String>, AccessError> {
        self.server_access(auth, keyless_source)
            .await
            .map(|access| access.server_ids)
    }
    pub async fn server_access(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        keyless_source: bool,
    ) -> Result<ServerAccess, AccessError> {
        if let Some(caller) = auth {
            if source_identity(caller).has_managed_agent_policy {
                return Ok(ServerAccess {
                    server_ids: self.managed_agent_servers(caller).await?,
                    scope: AccessScope::Scoped,
                });
            }
            if key_identity(caller).mcp_admitted_user_subject {
                return Ok(
                    match Box::pin(self.resolve_admitted_subject_servers(caller, None)).await {
                        Ok(server_ids) => ServerAccess {
                            server_ids,
                            scope: AccessScope::Unscoped,
                        },
                        Err(error) => {
                            warn!("Failed to get allowed MCP servers: {error}");
                            server_access::denied(&self.reads, auth).await
                        }
                    },
                );
            }
        }
        Ok(server_access::guarded(self, auth, keyless_source).await)
    }
    pub async fn managed_agent_servers(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Vec<String>, AccessError> {
        if !source_identity(auth).has_managed_agent_policy {
            return Ok(Vec::new());
        }
        match managed_agents::resolve(self, auth).await {
            Ok(servers) => Ok(servers),
            Err(error) => {
                warn!("Agent MCP policy is unavailable: {error}");
                Err(AccessError::Identity(AgentIdentityFailure {
                    code: FailureCode::PolicyUnavailable,
                    message: "Agent MCP policy is unavailable".to_owned(),
                }))
            }
        }
    }
    pub async fn delegated_resource_subject(
        &self,
        user_id: &str,
    ) -> Result<UserAPIKeyAuth, AccessError> {
        self.human
            .reload_admitted_user(user_id, true)
            .await
            .map(with_explicit_grants_only)
            .map_err(AccessError::from)
    }
    pub async fn admitted_subject_sources(
        &self,
        auth: &UserAPIKeyAuth,
        allowed_team_ids: Option<&BTreeSet<String>>,
    ) -> Vec<UserAPIKeyAuth> {
        let identity = source_identity(auth);
        let mut sources = vec![scoped_source_auth(auth, None, identity.org_id, true)];
        let Some(user_id) = identity.user_id.filter(|_| self.reads.has_database()) else {
            return sources;
        };
        let fresh = identity.requires_fresh_policy;
        for team_id in self.grants.user_team_ids(user_id, fresh).await {
            if allowed_team_ids.is_some_and(|allowed| !allowed.contains(&team_id)) {
                continue;
            }
            if let Some(team) = self.roster_team(&team_id, auth).await {
                sources.push(scoped_source_auth(
                    auth,
                    Some(&team_id),
                    team.organization_id.as_deref().or(identity.org_id),
                    false,
                ));
            }
        }
        sources
    }
    pub async fn roster_team(&self, team_id: &str, auth: &UserAPIKeyAuth) -> Option<SourceTeam> {
        let identity = source_identity(auth);
        let user_id = identity.user_id.filter(|_| self.reads.has_database())?;
        match roster::checked(&self.reads, team_id, auth, user_id).await {
            Ok(team) => team,
            Err(error) => {
                warn!(
                    "MCP admitted-subject source team {team_id:?} unresolvable, skipping: {error}"
                );
                None
            }
        }
    }
    pub async fn admitted_source_grants(
        &self,
        auth: &UserAPIKeyAuth,
        allowed_team_ids: Option<&BTreeSet<String>>,
    ) -> Result<Vec<SourceGrant>, AccessError> {
        let mut grants = Vec::new();
        for source in self.admitted_subject_sources(auth, allowed_team_ids).await {
            let servers = self
                .allowed_servers(Some(&source), true)
                .await?
                .into_iter()
                .collect();
            grants.push(SourceGrant { source, servers });
        }
        if let Some(scope) = self.toolset_scope(auth).await? {
            for grant in &mut grants {
                grant.servers.retain(|server| scope.contains_key(server));
            }
        }
        Ok(grants)
    }
    pub async fn toolset_scope(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Option<ToolsetScope>, AccessError> {
        let identity = source_identity(auth);
        let Some(toolset) = identity.mcp_toolset_id else {
            return Ok(None);
        };
        Ok(Some(
            self.registry
                .resolve_toolset_scope(&[toolset.to_owned()], identity.requires_fresh_policy)
                .await?,
        ))
    }
    // ast-grep-ignore: no-long-names - B4672 calls the admitted subject server union by this name
    pub async fn resolve_admitted_subject_servers(
        &self,
        auth: &UserAPIKeyAuth,
        allowed_team_ids: Option<&BTreeSet<String>>,
    ) -> Result<Vec<String>, AccessError> {
        let mut grants = self.admitted_source_grants(auth, allowed_team_ids).await?;
        if let [source] = grants.as_mut_slice() {
            return Ok(take(&mut source.servers).into_iter().collect());
        }
        let union: IndexSet<_> = grants.into_iter().flat_map(|grant| grant.servers).collect();
        Ok(union.into_iter().collect())
    }
    pub async fn billing_auth_for_tool_call(
        &self,
        auth: &UserAPIKeyAuth,
        tool_name: &str,
    ) -> UserAPIKeyAuth {
        if !key_identity(auth).mcp_admitted_user_subject {
            return auth.clone();
        }
        let result = async {
            let Some(server) = self.registry.server_id_for_tool(tool_name)? else {
                return Ok(None);
            };
            self.attributing_source_for_server(auth, &server, None)
                .await
        }
        .await;
        match result {
            Ok(Some(source)) => {
                let identity = source_identity(&source);
                identity.team_id.map_or_else(
                    || auth.clone(),
                    |team| billed_auth(auth, team, identity.org_id),
                )
            }
            Ok(None) => auth.clone(),
            Err(error) => {
                warn!(
                    "MCP billing attribution failed for {tool_name:?}, billing the user: {error}"
                );
                auth.clone()
            }
        }
    }
    pub async fn attributing_source_for_server(
        &self,
        auth: &UserAPIKeyAuth,
        server_id: &str,
        source_grants: Option<&[SourceGrant]>,
    ) -> Result<Option<UserAPIKeyAuth>, AccessError> {
        let computed;
        let grants = match source_grants.filter(|grants| !grants.is_empty()) {
            Some(given) => given,
            None => {
                computed = self.admitted_source_grants(auth, None).await?;
                &computed
            }
        };
        Ok(attributing_source(grants, server_id).map(|grant| grant.source.clone()))
    }
    // ast-grep-ignore: no-long-names - the admitted reload's TeamLimits adapter calls this owner
    pub async fn admitted_subject_team_rpm_limits(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Option<TeamRpmLimits> {
        match rpm_limits::resolve(self, auth).await {
            Ok(limits) => limits,
            Err(error) => {
                warn!("Failed to resolve per-team MCP rpm limits for admitted subject: {error}");
                None
            }
        }
    }
}
