use crate::agent_policy::ManagedAgentMode;
use crate::resolved_key::auth::{AuthExtra, UserAPIKeyAuth};

#[cfg(any(test, feature = "mcp-test-fixtures"))]
#[path = "source_auth/fixtures/admitted.rs"]
pub mod fixtures;
mod reset;
mod tests;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagedPolicy {
    Absent,
    Present,
}

pub type AuthFlag = bool;

#[derive(Clone, Copy, Debug)]
pub struct SourceIdentity<'auth> {
    pub user_id: Option<&'auth str>,
    pub team_id: Option<&'auth str>,
    pub org_id: Option<&'auth str>,
    pub end_user_id: Option<&'auth str>,
    pub agent_id: Option<&'auth str>,
    pub requires_fresh_policy: bool,
    pub mcp_toolset_id: Option<&'auth str>,
    pub mcp_session_resource_server_id: Option<&'auth str>,
    pub via_virtual_key: AuthFlag,
    pub mcp_explicit_grants_only: bool,
    pub has_managed_agent_policy: ManagedPolicy,
}

#[derive(Clone, Copy, Debug)]
pub struct ManagedContextView<'auth> {
    pub autonomous: bool,
    pub user_id: Option<&'auth str>,
}

#[must_use]
pub fn scoped_source_auth(
    auth: &UserAPIKeyAuth,
    team_id: Option<&str>,
    org_id: Option<&str>,
    carry_user_grants: bool,
) -> UserAPIKeyAuth {
    let mut scoped = auth.clone();
    reset::clear_view(&mut scoped.view);
    scoped.extra = AuthExtra::default();
    scoped.managed_delegation_verified = false;
    let original = &auth.view.token;
    let target = &mut scoped.view.token;
    target.user_id.clone_from(&original.user_id);
    target.team_id = team_id.map(str::to_owned);
    target.org_id = org_id.map(str::to_owned);
    let extra = &mut scoped.extra;
    extra
        .parent_otel_span
        .clone_from(&auth.extra.parent_otel_span);
    extra.requires_fresh_policy = auth.extra.requires_fresh_policy;
    extra.mcp_access.mcp_explicit_grants_only = auth.extra.mcp_access.mcp_explicit_grants_only;
    if carry_user_grants {
        target
            .object_permission
            .clone_from(&original.object_permission);
        target
            .object_permission_id
            .clone_from(&original.object_permission_id);
        target
            .access_group_ids
            .clone_from(&original.access_group_ids);
    }
    scoped
}

#[must_use]
pub fn billed_auth(auth: &UserAPIKeyAuth, team_id: &str, org_id: Option<&str>) -> UserAPIKeyAuth {
    let mut billed = auth.clone();
    billed.view.token.team_id = Some(team_id.to_owned());
    billed.view.token.org_id = org_id.map(str::to_owned);
    billed
}

#[must_use]
pub fn source_identity(auth: &UserAPIKeyAuth) -> SourceIdentity<'_> {
    SourceIdentity {
        user_id: auth.view.token.user_id.as_deref(),
        team_id: auth.view.token.team_id.as_deref(),
        org_id: auth.view.token.org_id.as_deref(),
        end_user_id: auth.view.end_user_id.as_deref(),
        agent_id: auth.view.token.agent_id.as_deref(),
        requires_fresh_policy: auth.extra.requires_fresh_policy,
        mcp_toolset_id: auth.extra.mcp_toolset_id.as_deref(),
        mcp_session_resource_server_id: auth.extra.mcp_session_resource_server_id.as_deref(),
        via_virtual_key: auth.extra.provenance.via_virtual_key,
        mcp_explicit_grants_only: auth.extra.mcp_access.mcp_explicit_grants_only,
        has_managed_agent_policy: if auth.extra.managed_agent_policy.is_some() {
            ManagedPolicy::Present
        } else {
            ManagedPolicy::Absent
        },
    }
}

#[must_use]
pub fn managed_context(auth: &UserAPIKeyAuth) -> Option<ManagedContextView<'_>> {
    let context = auth.extra.managed_agent_context.as_ref()?;
    Some(ManagedContextView {
        autonomous: context.mode == ManagedAgentMode::Autonomous,
        user_id: context.user_id.as_deref(),
    })
}

#[must_use]
pub const fn with_explicit_grants_only(mut auth: UserAPIKeyAuth) -> UserAPIKeyAuth {
    auth.extra.mcp_access.mcp_explicit_grants_only = true;
    auth
}
