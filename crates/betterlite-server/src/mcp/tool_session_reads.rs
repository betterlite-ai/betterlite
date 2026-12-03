use betterlite_auth::auth_cache::copy::copy_for_cache;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::auth::object_permission_hydration::error::EntitlementError;
use betterlite_mcp::auth::object_permission_hydration::grants::toolset_tools_for_server;
use betterlite_mcp::auth::object_permission_hydration::principal::{
    key_object_permission_hydrated, team_object_permission,
};
use betterlite_mcp::auth::object_permission_hydration::reads::{
    ObjectPermission, ObjectPermissionReads,
};
use betterlite_mcp::auth::object_permission_hydration::record::McpAuth;
use betterlite_mcp::ceilings::live::ExpansionReads;
use betterlite_mcp::server_grants::ToolGrants;
use betterlite_mcp::tool_access::ToolReadError;
use betterlite_mcp::tool_access::ToolReads;
use betterlite_mcp::ui_session::{SessionReadError, SessionReads};
use std::error::Error as StdError;
use std::future::Future;
mod tests;

pub trait RegistryTools: ExpansionReads {
    type Error: StdError + Send + Sync + 'static;
    fn operator_open_server_ids(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<String>, ToolReadError<Self::Error>>> + Send;
}
pub struct LiveToolReads<Permissions, Registry> {
    pub permissions: Permissions,
    pub registry: Registry,
}
pub struct LiveSessionReads<Permissions> {
    pub permissions: Permissions,
}
impl<P: ObjectPermissionReads, R: RegistryTools<Error = P::Error>> ToolReads
    for LiveToolReads<P, R>
{
    type Error = P::Error;
    fn key_object_permission(&self, auth: &UserAPIKeyAuth) -> Option<ObjectPermission> {
        match McpAuth::from_auth(&copy_for_cache(auth)) {
            Ok(record) => record.object_permission,
            Err(error) => {
                tracing::warn!("Failed to read key object permission: {error}");
                None
            }
        }
    }
    async fn team_object_permission(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Option<ObjectPermission>, ToolReadError<Self::Error>> {
        read_permission(&self.permissions, auth, Principal::Team)
            .await
            .map_err(|SessionReadError::Failed(message)| ToolReadError::Failed(message))
    }
    async fn toolset_tools_for_server(
        &self,
        permission: Option<&ObjectPermission>,
        server_id: &str,
        fresh: bool,
    ) -> Result<Option<Vec<String>>, ToolReadError<Self::Error>> {
        toolset_tools_for_server(&self.permissions, permission, server_id, fresh)
            .await
            .map_err(tool_fault)
    }
    async fn operator_open_server_ids(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Vec<String>, ToolReadError<Self::Error>> {
        self.registry.operator_open_server_ids(auth).await
    }
    fn expand_tool_permissions(&self, map: Option<&ToolGrants>) -> ToolGrants {
        self.registry.expand_tool_permissions(map)
    }
}
impl<P: ObjectPermissionReads> SessionReads for LiveSessionReads<P> {
    async fn key_object_permission_hydrated(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Option<ObjectPermission>, SessionReadError> {
        read_permission(&self.permissions, auth, Principal::Key).await
    }
    async fn team_object_permission(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Option<ObjectPermission>, SessionReadError> {
        read_permission(&self.permissions, auth, Principal::Team).await
    }
}
fn tool_fault<Source>(error: EntitlementError<Source>) -> ToolReadError<Source>
where
    Source: StdError + 'static,
{
    match error {
        EntitlementError::Unloadable(unloadable) => ToolReadError::Unloadable(unloadable),
        EntitlementError::Read { source } => ToolReadError::Failed(source.to_string()),
    }
}
fn session_permission<Source>(
    result: Result<Option<ObjectPermission>, Source>,
) -> Result<Option<ObjectPermission>, SessionReadError>
where
    Source: StdError,
{
    match result {
        Ok(row) => Ok(row),
        Err(error) => Err(SessionReadError::Failed(error.to_string())),
    }
}

enum Principal {
    Key,
    Team,
}
async fn read_permission<Reads>(
    reads: &Reads,
    auth: &UserAPIKeyAuth,
    principal: Principal,
) -> Result<Option<ObjectPermission>, SessionReadError>
where
    Reads: ObjectPermissionReads,
{
    let record = McpAuth::from_auth(&copy_for_cache(auth))
        .map_err(|error| SessionReadError::Failed(error.to_string()))?;
    let result = match principal {
        Principal::Key => key_object_permission_hydrated(reads, &record).await,
        Principal::Team => team_object_permission(reads, &record).await,
    };
    session_permission(result)
}
