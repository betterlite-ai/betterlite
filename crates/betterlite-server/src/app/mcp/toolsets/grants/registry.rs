mod tests;

use std::future::{Future, ready};
use std::sync::PoisonError;

use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use betterlite_mcp::access::{AccessReadError, RegistryReads, ToolsetScope};
use betterlite_mcp::ceilings::live::{AdmissionMarkReads, ExpansionReads};
use betterlite_mcp::ceilings::reads::AdmissionMarks;
use betterlite_mcp::registry::permissions::PermissionExpansion as _;
use betterlite_mcp::registry::tool_owner::ToolOwnerLookups as _;
use betterlite_mcp::server_grants::{RegistryGrantReads, ToolGrants};

use super::Policy;
use super::union::resolve;

impl RegistryReads for &Policy<'_> {
    fn expand_permission_list(&self, names: &[String]) -> Result<Vec<String>, AccessReadError> {
        Ok(self.input.registry.expand_permission_list(names))
    }

    async fn resolve_toolset_scope(
        &self,
        ids: &[String],
        fresh: bool,
    ) -> Result<ToolsetScope, AccessReadError> {
        resolve(self, ids, fresh)
            .await
            .map_err(|error| AccessReadError::Failed(error.to_string()))
    }

    fn server_id_for_tool(&self, name: &str) -> Result<Option<String>, AccessReadError> {
        let live = &self.input.grants.state.shared.mcp_registry;
        let owners = live.owners.read().unwrap_or_else(PoisonError::into_inner);
        Ok(self
            .input
            .registry
            .server_for_tool_name(name, &owners, &live.prefixes, &live.parts.stdio)
            .map(|server| server.fields.server_id.clone()))
    }
}

impl RegistryGrantReads for &Policy<'_> {
    fn expand_permission_list(
        &self,
        identifiers: &[String],
    ) -> impl Future<Output = Vec<String>> + Send {
        ready(ExpansionReads::expand_permission_list(self, identifiers))
    }

    fn expand_tool_permissions(
        &self,
        tool_permissions: Option<&ToolGrants>,
    ) -> impl Future<Output = ToolGrants> + Send {
        ready(ExpansionReads::expand_tool_permissions(
            self,
            tool_permissions,
        ))
    }

    fn registry_server_ids(&self) -> impl Future<Output = Vec<String>> + Send {
        let ids: Vec<String> = self
            .input
            .registry
            .get_registry()
            .into_iter()
            .map(|server| server.fields.server_id.clone())
            .collect();
        ready(ids)
    }
}

impl ExpansionReads for &Policy<'_> {
    fn expand_permission_list(&self, identifiers: &[String]) -> Vec<String> {
        self.input.registry.expand_permission_list(identifiers)
    }

    fn expand_tool_permissions(&self, tool_permissions: Option<&ToolGrants>) -> ToolGrants {
        self.input
            .registry
            .expand_tool_permissions(tool_permissions)
    }
}

impl AdmissionMarkReads for &Policy<'_> {
    fn admission_marks(&self, auth: &UserAPIKeyAuth) -> AdmissionMarks {
        AdmissionMarks {
            admitted_user_subject: key_identity(auth).mcp_admitted_user_subject,
            explicit_grants_only: source_identity(auth).mcp_explicit_grants_only,
        }
    }
}
