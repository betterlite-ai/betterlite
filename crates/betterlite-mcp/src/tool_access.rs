use crate::access::{AccessError, AccessReads, McpAccess, RegistryReads};
use crate::auth::object_permission_hydration::error::UnloadableEntitlementError;
use crate::auth::object_permission_hydration::reads::ObjectPermission;
use crate::ceilings::error::CeilingsError;
use crate::ceilings::reads::CeilingReads;
use crate::ceilings::user::UserCeilings as _;
use crate::server_grants::GrantReads;
use crate::server_grants::ToolGrants;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::admitted_user::DelegatedHuman;
use betterlite_auth::identity::{AgentIdentityFailure, FailureCode};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::{ManagedPolicy, source_identity};
use checks::tool_is_granted;
use std::collections::BTreeSet;
use std::error::Error as StdError;
use std::future::Future;

mod admitted_subject;
mod allowed_tools;
pub mod checks;
mod managed;
pub(crate) mod tests;

pub trait ToolReads: Send + Sync {
    type Error: StdError + Send + Sync + 'static;
    fn key_object_permission(&self, auth: &UserAPIKeyAuth) -> Option<ObjectPermission>;
    fn team_object_permission(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Option<ObjectPermission>, ToolReadError<Self::Error>>> + Send;
    fn toolset_tools_for_server(
        &self,
        permission: Option<&ObjectPermission>,
        server_id: &str,
        fresh: bool,
    ) -> impl Future<Output = Result<Option<Vec<String>>, ToolReadError<Self::Error>>> + Send;
    fn operator_open_server_ids(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<String>, ToolReadError<Self::Error>>> + Send;
    fn expand_tool_permissions(&self, map: Option<&ToolGrants>) -> ToolGrants;
}

#[derive(Debug, thiserror::Error)]
pub enum ToolReadError<Source: StdError + 'static> {
    #[error(transparent)]
    Unloadable(UnloadableEntitlementError<Source>),
    #[error("{0}")]
    Failed(String),
}
#[derive(Debug, thiserror::Error)]
pub enum ToolAccessError<Read: StdError + 'static, Ceiling: StdError + 'static> {
    #[error(transparent)]
    Read(#[from] ToolReadError<Read>),
    #[error(transparent)]
    Access(#[from] AccessError),
    #[error(transparent)]
    Ceiling(#[from] CeilingsError<Ceiling>),
}
impl<Read: StdError + 'static, Ceiling: StdError + 'static> ToolAccessError<Read, Ceiling> {
    #[must_use]
    pub const fn is_unloadable(&self) -> bool {
        matches!(
            self,
            Self::Read(ToolReadError::Unloadable(_)) | Self::Ceiling(CeilingsError::Unloadable(_))
        )
    }
}

pub type ToolResult<Value, Read, Ceiling> =
    Result<Value, ToolAccessError<<Read as ToolReads>::Error, <Ceiling as CeilingReads>::Error>>;
pub struct ToolAccess<
    R: AccessReads,
    V: RegistryReads,
    G: GrantReads,
    C: CeilingReads,
    H: DelegatedHuman,
    T: ToolReads,
> {
    pub access: McpAccess<R, V, G, C, H>,
    pub tools: T,
}
impl<
    R: AccessReads,
    V: RegistryReads,
    G: GrantReads,
    C: CeilingReads,
    H: DelegatedHuman,
    T: ToolReads,
> ToolAccess<R, V, G, C, H, T>
{
    pub async fn allowed_tools_for_server(
        &self,
        server_id: &str,
        auth: Option<&UserAPIKeyAuth>,
        keyless_source: bool,
    ) -> ToolResult<Option<Vec<String>>, T, C> {
        let Some(caller) = auth else {
            return Ok(None);
        };
        if source_identity(caller).has_managed_agent_policy == ManagedPolicy::Present {
            return self.managed_agent_tools(server_id, caller).await;
        }
        if key_identity(caller).mcp_admitted_user_subject {
            return Ok(allowed_tools::guard(
                self.admitted_subject_tools(server_id, caller, None).await,
                caller,
                keyless_source,
            ));
        }
        self.single_credential_tools(server_id, caller, keyless_source)
            .await
    }
    pub async fn single_credential_tools(
        &self,
        server_id: &str,
        auth: &UserAPIKeyAuth,
        keyless_source: bool,
    ) -> ToolResult<Option<Vec<String>>, T, C> {
        Ok(allowed_tools::guard(
            allowed_tools::resolve(self, server_id, auth, keyless_source).await,
            auth,
            keyless_source,
        ))
    }
    pub async fn admitted_subject_tools(
        &self,
        server_id: &str,
        auth: &UserAPIKeyAuth,
        allowed_team_ids: Option<&BTreeSet<String>>,
    ) -> ToolResult<Option<Vec<String>>, T, C> {
        let open = self
            .tools
            .operator_open_server_ids(auth)
            .await?
            .iter()
            .any(|id| id == server_id)
            || self.access.ceilings.admin_view_unscoped(Some(auth)).await;
        let mut allowed = BTreeSet::new();
        for grant in self
            .access
            .admitted_source_grants(auth, allowed_team_ids)
            .await?
        {
            if !grant.servers.contains(server_id)
                && !(open && source_identity(&grant.source).team_id.is_none())
            {
                continue;
            }
            let tools = self
                .single_credential_tools(server_id, &grant.source, true)
                .await?;
            let Some(names) = tools else {
                return self.narrow_to_toolset(None, server_id, auth).await;
            };
            allowed.extend(names);
        }
        self.narrow_to_toolset(Some(allowed.into_iter().collect()), server_id, auth)
            .await
    }
    pub async fn narrow_to_toolset(
        &self,
        tools: Option<Vec<String>>,
        server_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> ToolResult<Option<Vec<String>>, T, C> {
        let Some(scope) = self.access.toolset_scope(auth).await? else {
            return Ok(tools);
        };
        let scoped: BTreeSet<_> = scope
            .get(server_id)
            .into_iter()
            .flatten()
            .filter(|name| tools.as_ref().is_none_or(|allowed| allowed.contains(name)))
            .cloned()
            .collect();
        Ok(Some(scoped.into_iter().collect()))
    }
    pub async fn is_tool_allowed_for_server(
        &self,
        tool_name: &str,
        server_id: &str,
        auth: Option<&UserAPIKeyAuth>,
    ) -> ToolResult<bool, T, C> {
        let allowed = self
            .allowed_tools_for_server(server_id, auth, false)
            .await?;
        Ok(tool_is_granted(tool_name, allowed.as_deref()))
    }
    pub async fn managed_agent_tools(
        &self,
        server_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> ToolResult<Option<Vec<String>>, T, C> {
        if !self
            .access
            .managed_agent_servers(auth)
            .await?
            .iter()
            .any(|id| id == server_id)
        {
            return Ok(Some(Vec::new()));
        }
        managed::resolve(self, server_id, auth)
            .await
            .map_err(|error| {
                tracing::warn!("Agent tool policy is unavailable: {error}");
                ToolAccessError::Access(AccessError::Identity(AgentIdentityFailure {
                    code: FailureCode::PolicyUnavailable,
                    message: "Agent tool policy is unavailable".to_owned(),
                }))
            })
    }
}
