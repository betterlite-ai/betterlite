#![cfg(test)]
use crate::mcp::credential_write::access::ServerAccess as _;
use crate::mcp::credential_write::tests::key;
use betterlite_auth::admitted_user::{AdmittedUserError, DelegatedHuman};
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::ui_session_identity::UiSessionTeams;
use betterlite_mcp::access::{
    AccessReadError, AccessReads, AccessSettings, BudgetState, McpAccess, RegistryReads,
    SourceTeam, ToolsetScope,
};
use betterlite_mcp::auth::object_permission_hydration::reads::{
    CachedLink, EndUserEntitlement, ObjectPermission, ObjectPermissionReads, OrgPermissionLink,
};
use betterlite_mcp::ceilings::Ceilings;
use betterlite_mcp::ceilings::error::CeilingReadError;
use betterlite_mcp::ceilings::reads::{AdmissionMarks, CeilingReads};
use betterlite_mcp::server_grants::error::GrantReadError;
use betterlite_mcp::server_grants::{
    GrantReads, RegistryGrantReads, ServerGrants, TeamRecord, ToolGrants,
};
use betterlite_mcp::ui_session::{
    ContextServers, SessionReadError, SessionReads, UiSession, UiSessionError,
};
use rstest::rstest;
use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::io::Error as IoError;

struct Unused;
impl AccessReads for Unused {
    fn has_database(&self) -> bool {
        panic!("unused collaborator called");
    }
    async fn team(
        &self,
        _team_id: &str,
        _fresh: bool,
    ) -> Result<Option<SourceTeam>, AccessReadError> {
        panic!("unused collaborator called");
    }
    async fn team_budget_state(
        &self,
        _team_id: &str,
        _org_id: Option<&str>,
        _auth: &UserAPIKeyAuth,
    ) -> Result<BudgetState, AccessReadError> {
        panic!("unused collaborator called");
    }
    async fn key_declares_mcp_scope(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> Result<bool, AccessReadError> {
        panic!("unused collaborator called");
    }
    async fn key_or_team_declares_toolsets(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> Result<bool, AccessReadError> {
        panic!("unused collaborator called");
    }
    async fn managed_agent_ceilings(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Vec<Vec<String>>, AccessReadError> {
        panic!("unused collaborator called");
    }
}
impl RegistryReads for Unused {
    fn expand_permission_list(&self, _names: &[String]) -> Result<Vec<String>, AccessReadError> {
        Err(AccessReadError::Failed(
            "unused collaborator called".to_owned(),
        ))
    }
    async fn resolve_toolset_scope(
        &self,
        _ids: &[String],
        _fresh: bool,
    ) -> Result<ToolsetScope, AccessReadError> {
        panic!("unused collaborator called");
    }
    fn server_id_for_tool(&self, _name: &str) -> Result<Option<String>, AccessReadError> {
        Err(AccessReadError::Failed(
            "unused collaborator called".to_owned(),
        ))
    }
}
impl GrantReads for Unused {
    type Permissions = Self;
    type Registry = Self;
    fn permissions(&self) -> &Self::Permissions {
        panic!("unused collaborator called");
    }
    fn registry(&self) -> &Self::Registry {
        panic!("unused collaborator called");
    }
    async fn team(
        &self,
        _team_id: &str,
        _requires_fresh_policy: bool,
    ) -> Result<Option<TeamRecord>, GrantReadError> {
        panic!("unused collaborator called");
    }
    async fn user_team_ids(
        &self,
        _user_id: &str,
        _requires_fresh_policy: bool,
    ) -> Result<Option<Vec<String>>, GrantReadError> {
        panic!("unused collaborator called");
    }
    async fn access_group_server_ids(
        &self,
        _access_group_ids: &[String],
        _requires_fresh_policy: bool,
    ) -> Result<Vec<String>, GrantReadError> {
        panic!("unused collaborator called");
    }
    async fn servers_from_access_groups(
        &self,
        _access_groups: &[String],
        _requires_fresh_policy: bool,
    ) -> Result<Vec<String>, GrantReadError> {
        panic!("unused collaborator called");
    }
}
impl RegistryGrantReads for Unused {
    async fn expand_permission_list(&self, _identifiers: &[String]) -> Vec<String> {
        panic!("unused collaborator called");
    }
    async fn expand_tool_permissions(&self, _tool_permissions: Option<&ToolGrants>) -> ToolGrants {
        panic!("unused collaborator called");
    }
    async fn registry_server_ids(&self) -> Vec<String> {
        panic!("unused collaborator called");
    }
}
impl CeilingReads for Unused {
    type Error = IoError;
    fn has_database(&self) -> bool {
        panic!("unused collaborator called");
    }
    fn admission_marks(&self, _auth: &UserAPIKeyAuth) -> AdmissionMarks {
        panic!("unused collaborator called");
    }
    fn requires_fresh_policy(&self, _auth: Option<&UserAPIKeyAuth>) -> bool {
        panic!("unused collaborator called");
    }
    async fn org_object_permission(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> Result<Option<ObjectPermission>, CeilingReadError<Self::Error>> {
        panic!("unused collaborator called");
    }
    async fn end_user_object_permission(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> Result<Option<ObjectPermission>, CeilingReadError<Self::Error>> {
        panic!("unused collaborator called");
    }
    async fn user_object_permission(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> Result<Option<ObjectPermission>, CeilingReadError<Self::Error>> {
        panic!("unused collaborator called");
    }
    async fn agent_object_permission(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> Result<Option<ObjectPermission>, CeilingReadError<Self::Error>> {
        panic!("unused collaborator called");
    }
    async fn team_object_permission(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> Result<Option<ObjectPermission>, CeilingReadError<Self::Error>> {
        panic!("unused collaborator called");
    }
    async fn servers_from_access_groups(
        &self,
        _access_groups: &[String],
        _requires_fresh_policy: bool,
    ) -> Result<Vec<String>, CeilingReadError<Self::Error>> {
        panic!("unused collaborator called");
    }
    async fn team_servers(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> Result<Vec<String>, CeilingReadError<Self::Error>> {
        panic!("unused collaborator called");
    }
    async fn toolset_tool_permissions(
        &self,
        _permission: Option<&ObjectPermission>,
        _requires_fresh_policy: bool,
    ) -> Result<ToolGrants, CeilingReadError<Self::Error>> {
        panic!("unused collaborator called");
    }
    async fn toolset_tools_for_server(
        &self,
        _permission: Option<&ObjectPermission>,
        _server_id: &str,
        _requires_fresh_policy: bool,
    ) -> Result<Option<Vec<String>>, CeilingReadError<Self::Error>> {
        panic!("unused collaborator called");
    }
    fn expand_permission_list(&self, _identifiers: &[String]) -> Vec<String> {
        panic!("unused collaborator called");
    }
    fn expand_tool_permissions(&self, _tool_permissions: Option<&ToolGrants>) -> ToolGrants {
        panic!("unused collaborator called");
    }
    async fn agent_access_group_server_ids(
        &self,
        _agent_id: &str,
    ) -> Result<Option<Vec<String>>, CeilingReadError<Self::Error>> {
        panic!("unused collaborator called");
    }
    async fn agent_caller_auth(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<UserAPIKeyAuth>, CeilingReadError<Self::Error>> {
        panic!("unused collaborator called");
    }
    fn is_managed_agent(&self, _auth: Option<&UserAPIKeyAuth>) -> bool {
        panic!("unused collaborator called");
    }
}
impl SessionReads for Unused {
    async fn key_object_permission_hydrated(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<ObjectPermission>, SessionReadError> {
        panic!("unused collaborator called");
    }
    async fn team_object_permission(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<ObjectPermission>, SessionReadError> {
        panic!("unused collaborator called");
    }
}
impl ObjectPermissionReads for Unused {
    type Error = IoError;
    fn has_database(&self) -> bool {
        panic!("unused collaborator called");
    }
    fn management_ttl(&self) -> f64 {
        panic!("unused collaborator called");
    }
    async fn cached_link(&self, _key: &str) -> Result<CachedLink, Self::Error> {
        panic!("unused collaborator called");
    }
    async fn store_link(&self, _key: &str, _value: &str, _ttl: f64) -> Result<(), Self::Error> {
        panic!("unused collaborator called");
    }
    async fn permission(
        &self,
        _object_permission_id: &str,
        _check_db_only: bool,
    ) -> Result<Option<ObjectPermission>, Self::Error> {
        panic!("unused collaborator called");
    }
    async fn team_permission(
        &self,
        _team_id: &str,
        _check_db_only: bool,
    ) -> Result<Option<ObjectPermission>, Self::Error> {
        panic!("unused collaborator called");
    }
    async fn org_object_permission_link(
        &self,
        _org_id: &str,
    ) -> Result<OrgPermissionLink, Self::Error> {
        panic!("unused collaborator called");
    }
    async fn end_user_entitlement(
        &self,
        _end_user_id: &str,
    ) -> Result<Option<EndUserEntitlement>, Self::Error> {
        panic!("unused collaborator called");
    }
    async fn user_object_permission_link(
        &self,
        _user_id: &str,
        _check_db_only: bool,
    ) -> Result<Option<String>, Self::Error> {
        panic!("unused collaborator called");
    }
    async fn agent_object_permission_link(
        &self,
        _agent_id: &str,
    ) -> Result<Option<String>, Self::Error> {
        panic!("unused collaborator called");
    }
    async fn resolve_toolset_grants(
        &self,
        _toolset_ids: &[String],
        _check_db_only: bool,
    ) -> Result<BTreeMap<String, Vec<String>>, Self::Error> {
        panic!("unused collaborator called");
    }
}

#[async_trait::async_trait]
impl UiSessionTeams for Unused {
    fn has_database(&self) -> bool {
        panic!("unexpected dashboard read");
    }
    async fn user_teams(
        &self,
        _user: &str,
        _fresh: bool,
    ) -> Result<Option<Vec<String>>, UserLookupError> {
        panic!("unexpected dashboard read");
    }
}
impl DelegatedHuman for Unused {
    async fn reload_admitted_user(
        &self,
        _user: &str,
        _fresh: bool,
    ) -> Result<UserAPIKeyAuth, AdmittedUserError> {
        panic!("unexpected dashboard read");
    }
}
struct Lister(bool);
impl ContextServers for Lister {
    fn allowed_servers(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<String>, UiSessionError>> {
        ready(if self.0 {
            Ok(vec!["server".to_owned()])
        } else {
            Err(UiSessionError::Read(SessionReadError::Failed(
                "read".to_owned(),
            )))
        })
    }
}
#[rstest]
#[case::allowed("server", true)]
#[case::denied("other", false)]
#[tokio::test]
async fn delegates_to_session(#[case] server: &str, #[case] expected: bool) {
    let session = UiSession {
        access: McpAccess {
            settings: AccessSettings::default(),
            reads: Unused,
            registry: Unused,
            grants: ServerGrants { reads: Unused },
            ceilings: Ceilings { reads: Unused },
            human: Unused,
        },
        reads: Unused,
        teams: Unused,
    };
    let mut adapter = (session, Lister(true));
    assert_eq!(
        adapter.can_access(&key("{}"), server).await.unwrap(),
        expected
    );
    adapter.1.0 = false;
    assert!(matches!(
        adapter.can_access(&key("{}"), server).await,
        Err(UiSessionError::Read(_))
    ));
}
