mod tests;

use std::future::ready;

use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::admitted_user::TeamLimits;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use betterlite_mcp::access::{AccessReadError, RegistryReads, TeamRpmLimits, ToolsetScope};
use betterlite_mcp::auth::object_permission_hydration::reads::{
    CachedLink, EndUserEntitlement, ObjectPermission, ObjectPermissionReads, OrgPermissionLink,
};
use betterlite_mcp::ceilings::live::{AdmissionMarkReads, ExpansionReads};
use betterlite_mcp::ceilings::reads::AdmissionMarks;
use betterlite_mcp::registry::permissions::PermissionExpansion as _;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::server_grants::{RegistryGrantReads, ToolGrants};
use betterlite_server_mcp::mcp::live_admission::{AdmissionGates, AdmissionRequest, GateFailure};

// The MCP traits also require route admission and server grants. Agent lookups cannot authorize either.
pub(super) struct AgentOnly;

#[derive(Debug, thiserror::Error)]
#[error("agent source lookup cannot authorize MCP requests")]
pub(super) struct OutsideRoster;

impl AdmissionGates for AgentOnly {
    type Rejection = OutsideRoster;
    fn pre_db_read_checks(
        &self,
        _request: &AdmissionRequest,
    ) -> impl Future<Output = Result<(), GateFailure<Self::Rejection>>> + Send {
        ready(Err(GateFailure::Rejected(OutsideRoster)))
    }

    fn route_allowed(
        &self,
        _key: &UserAPIKeyAuth,
        _request: &AdmissionRequest,
    ) -> Result<(), GateFailure<Self::Rejection>> {
        Err(GateFailure::Rejected(OutsideRoster))
    }

    fn common_checks(
        &self,
        _key: &UserAPIKeyAuth,
        _request: &AdmissionRequest,
    ) -> impl Future<Output = Result<(), GateFailure<Self::Rejection>>> + Send {
        ready(Err(GateFailure::Rejected(OutsideRoster)))
    }
}

// Per-server MCP rate limits never apply to an agent grant.
impl TeamLimits for AgentOnly {
    fn team_rpm_limits(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Option<TeamRpmLimits>> + Send {
        ready(None)
    }
}

impl AdmissionMarkReads for AgentOnly {
    fn admission_marks(&self, auth: &UserAPIKeyAuth) -> AdmissionMarks {
        AdmissionMarks {
            admitted_user_subject: key_identity(auth).mcp_admitted_user_subject,
            explicit_grants_only: source_identity(auth).mcp_explicit_grants_only,
        }
    }
}

impl RegistryReads for AgentOnly {
    fn expand_permission_list(&self, _names: &[String]) -> Result<Vec<String>, AccessReadError> {
        Err(AccessReadError::Failed(OutsideRoster.to_string()))
    }

    fn resolve_toolset_scope(
        &self,
        _ids: &[String],
        _fresh: bool,
    ) -> impl Future<Output = Result<ToolsetScope, AccessReadError>> + Send {
        ready(Err(AccessReadError::Failed(OutsideRoster.to_string())))
    }

    fn server_id_for_tool(&self, _name: &str) -> Result<Option<String>, AccessReadError> {
        Err(AccessReadError::Failed(OutsideRoster.to_string()))
    }
}

pub(super) struct RegistryExpansion<'deps>(pub(super) &'deps SharedRegistry);

impl ExpansionReads for RegistryExpansion<'_> {
    // The synchronous ceiling port cannot wait for a registry reload.
    fn expand_permission_list(&self, identifiers: &[String]) -> Vec<String> {
        self.0
            .try_read()
            .map(|registry| registry.expand_permission_list(identifiers))
            .unwrap_or_default()
    }

    fn expand_tool_permissions(&self, tool_permissions: Option<&ToolGrants>) -> ToolGrants {
        self.0
            .try_read()
            .map(|registry| registry.expand_tool_permissions(tool_permissions))
            .unwrap_or_default()
    }
}

impl RegistryGrantReads for RegistryExpansion<'_> {
    async fn expand_permission_list(&self, identifiers: &[String]) -> Vec<String> {
        self.0.read().await.expand_permission_list(identifiers)
    }
    async fn expand_tool_permissions(&self, tool_permissions: Option<&ToolGrants>) -> ToolGrants {
        self.0
            .read()
            .await
            .expand_tool_permissions(tool_permissions)
    }
    async fn registry_server_ids(&self) -> Vec<String> {
        self.0
            .read()
            .await
            .get_all_mcp_server_ids()
            .into_iter()
            .collect()
    }
}

// B4671 reads only database availability here. B10126 reads the actual agent permissions through UserReads.
pub(super) struct RosterPermissions<'deps>(pub(super) &'deps TeamLookup);
type Answer<T> = Result<T, OutsideRoster>;
impl ObjectPermissionReads for RosterPermissions<'_> {
    type Error = OutsideRoster;

    fn has_database(&self) -> bool {
        self.0.database.is_some()
    }

    fn management_ttl(&self) -> f64 {
        self.0.permission_cache.management_ttl()
    }

    fn cached_link(&self, _key: &str) -> impl Future<Output = Answer<CachedLink>> + Send {
        ready(Err(OutsideRoster))
    }

    fn store_link(
        &self,
        _key: &str,
        _value: &str,
        _ttl: f64,
    ) -> impl Future<Output = Answer<()>> + Send {
        ready(Err(OutsideRoster))
    }

    fn permission(
        &self,
        _object_permission_id: &str,
        _check_db_only: bool,
    ) -> impl Future<Output = Answer<Option<ObjectPermission>>> + Send {
        ready(Err(OutsideRoster))
    }

    fn team_permission(
        &self,
        _team_id: &str,
        _check_db_only: bool,
    ) -> impl Future<Output = Answer<Option<ObjectPermission>>> + Send {
        ready(Err(OutsideRoster))
    }

    fn org_object_permission_link(
        &self,
        _org_id: &str,
    ) -> impl Future<Output = Answer<OrgPermissionLink>> + Send {
        ready(Err(OutsideRoster))
    }

    fn end_user_entitlement(
        &self,
        _end_user_id: &str,
    ) -> impl Future<Output = Answer<Option<EndUserEntitlement>>> + Send {
        ready(Err(OutsideRoster))
    }

    fn user_object_permission_link(
        &self,
        _user_id: &str,
        _check_db_only: bool,
    ) -> impl Future<Output = Answer<Option<String>>> + Send {
        ready(Err(OutsideRoster))
    }

    fn agent_object_permission_link(
        &self,
        _agent_id: &str,
    ) -> impl Future<Output = Answer<Option<String>>> + Send {
        ready(Err(OutsideRoster))
    }

    fn resolve_toolset_grants(
        &self,
        _toolset_ids: &[String],
        _check_db_only: bool,
    ) -> impl Future<Output = Answer<ToolGrants>> + Send {
        ready(Err(OutsideRoster))
    }
}
