use std::{collections::BTreeSet, sync::Arc};

use super::Ports;
use crate::app::mcp::{
    identity::access::{View, registry::union},
    toolsets::cache::AuthToolsetCache,
};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth as Auth;
use betterlite_mcp::{
    allowed_union::{UnionError, open::OpenChannels as _, toolsets::ToolsetPermissions as _},
    rest_access::{
        acting::{ActingPorts, ToolsetRef},
        allowed::AccessContexts,
        error::{RestAccessError as Error, RestDetail},
    },
    server_grants::ToolGrants,
    tool_access::{ToolAccess, ToolReadError, checks::tool_is_granted},
    toolset_cache::lookup::toolset_by_name_cached,
    toolset_scope::{
        ActingUsers, GrantedToolsets, ToolsetPermissions, ToolsetScope, ToolsetScopeError,
    },
    ui_session::ContextServers as _,
};
use betterlite_server_mcp::mcp::{
    management_server_access::AccessibleServerSources as _,
    tool_precheck::checks::KeyTeamToolAccess,
    tool_session_reads::{LiveToolReads, RegistryTools},
};

impl RegistryTools for &View<'_> {
    type Error = UnionError;
    async fn operator_open_server_ids(
        &self,
        auth: &Auth,
    ) -> Result<Vec<String>, ToolReadError<UnionError>> {
        Ok(union(self).open_server_ids(Some(auth), None, None).await)
    }
}
impl ActingUsers for &View<'_> {
    async fn acting_user_auth(&self, auth: &Auth) -> Result<Auth, ToolsetScopeError> {
        Ok(self.session().acting_user_auth(auth).await)
    }
}
impl GrantedToolsets for &View<'_> {
    async fn granted_toolset_ids(&self, auth: &Auth) -> BTreeSet<String> {
        Box::pin(self.session().granted_toolset_ids(auth)).await
    }
}
impl ToolsetPermissions for &View<'_> {
    async fn toolset_permissions(
        &self,
        ids: &[String],
        fresh: bool,
    ) -> Result<ToolGrants, ToolsetScopeError> {
        union(self)
            .resolve_toolset_permissions(ids, fresh)
            .await
            .map_err(|error| ToolsetScopeError::Port(error.to_string()))
    }
}

impl AccessContexts for Ports {
    async fn contexts(&self, auth: &Auth) -> Result<Vec<Auth>, Error> {
        self.sources
            .effective_auth_contexts(auth)
            .await
            .map_err(|error| Error::Port(error.to_string()))
    }
    async fn allowed_servers(&self, auth: &Auth) -> Result<Vec<String>, Error> {
        self.sources
            .allowed_servers(auth)
            .await
            .map_err(|error| Error::Port(error.to_string()))
    }
}
impl ActingPorts for Ports {
    async fn acting_user_auth(&self, auth: &Auth) -> Result<Auth, Error> {
        let data = self
            .sources
            .snapshot()
            .await
            .map_err(|error| Error::Port(error.to_string()))?;
        let models = data.models();
        Ok(data.view(&models).session().acting_user_auth(auth).await)
    }
    async fn toolset_by_name(&self, name: &str) -> Result<Option<ToolsetRef>, Error> {
        let data = self
            .sources
            .snapshot()
            .await
            .map_err(|error| Error::Port(error.to_string()))?;
        let store = data.tools.as_ref().ok_or_else(|| Error::Http {
            status: 500,
            detail: RestDetail::Error {
                error: "Database not available. Connect a database to your proxy".to_owned(),
            },
        })?;
        let cache = AuthToolsetCache {
            cache: Arc::clone(&self.state.shared.auth_cache),
        };
        let found = toolset_by_name_cached(&cache, store, name)
            .await
            .map_err(|error| Error::Port(error.to_string()))?;
        Ok(found.map(|row| ToolsetRef {
            toolset_id: row.toolset_id,
        }))
    }
    async fn apply_toolset_scope(&self, auth: &Auth, id: &str) -> Result<Auth, Error> {
        let data = self
            .sources
            .snapshot()
            .await
            .map_err(|error| Error::Port(error.to_string()))?;
        let models = data.models();
        let view = &data.view(&models);
        let scope = ToolsetScope {
            acting: view,
            granted: view,
            permissions: view,
        };
        Ok(Box::pin(scope.apply_toolset_scope(auth, id)).await?)
    }
}

pub(super) async fn permissions(
    ports: &Ports,
    id: &str,
    auth: &Auth,
) -> Result<Option<Vec<String>>, Error> {
    let data = ports
        .sources
        .snapshot()
        .await
        .map_err(|error| Error::Port(error.to_string()))?;
    let models = data.models();
    let view = &data.view(&models);
    let access = ToolAccess {
        access: view.session().access,
        tools: LiveToolReads {
            permissions: view,
            registry: view,
        },
    };
    Box::pin(access.allowed_tools_for_server(id, Some(auth), false))
        .await
        .map_err(|error| Error::Port(error.to_string()))
}

#[async_trait]
impl KeyTeamToolAccess for Ports {
    type Error = Error;
    async fn is_tool_allowed_for_server(
        &self,
        name: &str,
        id: &str,
        auth: &Auth,
    ) -> Result<bool, Error> {
        let allowed = permissions(self, id, auth).await?;
        Ok(tool_is_granted(name, allowed.as_deref()))
    }
}
