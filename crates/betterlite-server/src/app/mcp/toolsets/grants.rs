mod tests;

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_cache::copy::copy_for_cache;
use betterlite_auth::auth_model_lists::lists::dedup_first;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_prefetch::permission::lookup::{
    ObjectPermissionSource, PermissionStores, get_object_permission,
};
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::auth_tenant_budgets::TenantAdmission;
use betterlite_auth::auth_tenant_budgets::organization::max_budget_check;
use betterlite_auth::auth_user_lookup::lookup::{UserLookup, UserLookupRequest};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::scoped_source_auth;
use betterlite_auth::subject_state::user_scim_deactivated;
use betterlite_auth::team_budget_admission::TeamRequest as BudgetRequest;
use betterlite_auth::team_budget_admission::hard::team_max_budget_check;
use betterlite_auth::team_budget_admission::sources::Membership;
use betterlite_auth::ui_session_identity::is_ui_session_credential;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use betterlite_mcp::auth::object_permission_hydration::record::McpAuth;
use betterlite_mcp::ui_session::contexts::is_keyless_mcp_subject;
use betterlite_mcp::ui_session::toolsets::restricts_mcp;
use betterlite_server_mcp::mcp_toolsets_and_sessions::ports::GrantedToolsetIds;

use crate::state::ServerState;
use crate::state::central_auth_checks::CentralPorts;
use crate::state::end_user_identity::user_lookup;
use crate::state::shared::shared_stores;

pub(super) struct Grants {
    state: Arc<ServerState>,
    users: Option<Arc<UserLookup>>,
}

#[async_trait]
impl GrantedToolsetIds for Grants {
    async fn granted_toolset_ids(&self, auth: &UserAPIKeyAuth) -> BTreeSet<String> {
        let state = &self.state;
        let installed = state.virtual_key_auth.central_ports.install(
            state,
            || shared_stores(&state.shared),
            &state.shared.http.tracker,
        );
        let Some(ports) = installed else {
            tracing::warn!("MCP toolset grant readers unavailable");
            return BTreeSet::new();
        };
        let Ok(mut context) = McpAuth::from_auth(&copy_for_cache(auth)) else {
            tracing::warn!("MCP toolset grant context could not be decoded");
            return BTreeSet::new();
        };
        if is_keyless_mcp_subject(auth) {
            return Box::pin(self.subject_grants(&ports, auth, context)).await;
        }
        let teams = &ports.team_lookup;
        if let Some(ids) = own_grants(teams, &mut context).await {
            return ids;
        }
        let settings = &state.config.sections.mcp_access_requirements;
        if settings.require_key_mcp_access_defined {
            return BTreeSet::new();
        }
        let Some(id) = context.team_id.as_deref() else {
            return BTreeSet::new();
        };
        team(teams, id, context.requires_fresh_policy)
            .await
            .and_then(|row| row.fields.object_permission)
            .and_then(|permission| permission.mcp_toolsets)
            .unwrap_or_default()
            .into_iter()
            .collect()
    }
}

impl Grants {
    pub(super) fn new(state: &Arc<ServerState>) -> Self {
        let shared = &state.shared;
        let users = user_lookup(
            shared_stores(shared).as_ref(),
            &shared.auth_cache,
            &state.end_user_identity.validation.settings,
            &shared.http.tracker,
        );
        Self {
            state: Arc::clone(state),
            users,
        }
    }

    async fn subject_grants(
        &self,
        ports: &CentralPorts,
        auth: &UserAPIKeyAuth,
        mut context: McpAuth,
    ) -> BTreeSet<String> {
        let teams = &ports.team_lookup;
        let Some(user) = self.user(&context).await else {
            return own_grants(teams, &mut context).await.unwrap_or_default();
        };
        if is_ui_session_credential(auth) {
            context.object_permission = user.object_permission;
            context.object_permission_id = user.object_permission_id;
            context.org_id = user.organization_id;
        }
        // A keyless caller has independent grant sources, so a personal scope never hides a live team grant.
        let mut ids = own_grants(teams, &mut context).await.unwrap_or_default();
        for id in dedup_first(user.teams) {
            let Some(row) = team(teams, &id, context.requires_fresh_policy).await else {
                continue;
            };
            let base = &row.fields.base;
            let roster = &base.members_with_roles;
            if !roster
                .iter()
                .any(|member| member.base.user_id.as_ref() == Some(&user.user_id))
            {
                continue;
            }
            let org = base
                .organization_id
                .as_deref()
                .or(context.org_id.as_deref());
            let mut source = scoped_source_auth(auth, Some(&id), org, false);
            if self.within_budget(ports, &row, &mut source).await {
                let grant = row
                    .fields
                    .object_permission
                    .and_then(|item| item.mcp_toolsets);
                ids.extend(grant.unwrap_or_default());
            }
        }
        ids
    }

    async fn user(&self, context: &McpAuth) -> Option<LiteLLMUserTable> {
        let users = self.users.as_ref()?;
        let request = UserLookupRequest {
            user_id: context.user_id.as_deref(),
            sso_user_id: None,
            user_email: None,
            user_id_upsert: false,
            check_db_only: Some(context.requires_fresh_policy),
        };
        match Box::pin(users.get_user_object(request)).await {
            Ok(row) => row.filter(|user| !user_scim_deactivated(user)),
            Err(error) => {
                tracing::warn!(%error, "MCP toolset user lookup failed");
                None
            }
        }
    }

    async fn within_budget(
        &self,
        ports: &CentralPorts,
        row: &LiteLLMTeamTable,
        source: &mut UserAPIKeyAuth,
    ) -> bool {
        let checks = &ports.collaborators;
        let models = ModelAccessContext {
            view: Some(checks.view.as_ref()),
            global_model_aliases: &checks.global_model_aliases,
            compaction: None,
            provider: checks.provider.as_ref(),
            max_recurse_depth: self.state.auth_model_patterns.max_recurse_depth,
        };
        let limits = ports.member_checks.admission(&models);
        let request = BudgetRequest {
            team: Some(row),
            token: Some(source),
            user_email: None,
            model: &RequestedModels::None,
            membership: Membership::Unloaded,
        };
        if let Err(error) = team_max_budget_check(&limits, &request).await {
            tracing::warn!(%error, "MCP team budget check failed");
            return false;
        }
        let tenant = TenantAdmission {
            reader: checks.spend.as_ref(),
            alerts: Some(checks.tenant_alerts.as_ref()),
        };
        if let Err(error) =
            max_budget_check(Some(source), Some(row), Some(&ports.org), &tenant).await
        {
            tracing::warn!(%error, "MCP organization budget check failed");
            return false;
        }
        true
    }
}

// None means inheritance is allowed. A named permission that fails to load must never widen access.
async fn own_grants(teams: &TeamLookup, context: &mut McpAuth) -> Option<BTreeSet<String>> {
    let permission = if let Some(row) = context.object_permission.take() {
        row
    } else {
        let id = context.object_permission_id.as_deref()?;
        let source = ObjectPermissionSource {
            cache: teams.permission_cache.as_ref(),
            stores: teams.database.as_ref().map(|db| PermissionStores {
                normal: db.permission_reader.as_ref(),
                writer: db.permission_writer.as_ref(),
            }),
        };
        match get_object_permission(&source, id, context.requires_fresh_policy).await {
            Ok(Some(row)) => row,
            Ok(None) => return Some(BTreeSet::new()),
            Err(error) => {
                tracing::warn!(%error, "MCP toolset permission lookup failed");
                return Some(BTreeSet::new());
            }
        }
    };
    restricts_mcp(Some(&permission)).then(|| {
        permission
            .mcp_toolsets
            .unwrap_or_default()
            .into_iter()
            .collect()
    })
}

async fn team(teams: &TeamLookup, id: &str, fresh: bool) -> Option<LiteLLMTeamTable> {
    if id == UI_TEAM_ID || id.is_empty() {
        return None;
    }
    let request = TeamRequest {
        team_id: id,
        source: if fresh {
            TeamSource::Writer
        } else {
            TeamSource::CacheThenDatabase
        },
        team_id_upsert: false,
    };
    match get_team_object(teams, request).await {
        Ok(found) => Some(found.team),
        Err(error) => {
            tracing::warn!(%error, "MCP toolset team lookup failed");
            None
        }
    }
}
