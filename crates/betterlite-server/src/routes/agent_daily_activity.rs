use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
use betterlite_server_base::management_admins::adapters::{LookupUserReads, PostgresTeamReads};
use betterlite_server_base::management_admins::privileges::user_has_admin_privileges;
use betterlite_server_base::management_admins::scope::AdminCaller;
use betterlite_server_base::management_rbac::guard::AdminPrivileges;
use betterlite_server_mcp::agent_daily_activity::ports::AgentFeatures;
use betterlite_server_mcp::agent_daily_activity::postgres::AgentDatabase;
use betterlite_server_mcp::agent_daily_activity::request::router;
use betterlite_server_mcp::agent_daily_activity::scope::AgentActivityResolver;
use betterlite_server_spend::daily_activity_common::dependencies::daily_activity_dependencies;

use crate::app::agents::services::ServerAccess;
use crate::state::ServerState;
use crate::state::end_user_identity::wall_clock;
use crate::state::shared::routed_stores;

mod spend;
mod tests;

use self::spend::Pages;

pub(crate) struct AdminReads {
    users: Option<LookupUserReads>,
    teams: Option<PostgresTeamReads>,
}

#[async_trait]
impl AdminPrivileges for AdminReads {
    type Failure = Infallible;
    async fn has_admin_privileges(&self, caller: &AdminCaller<'_>) -> Result<bool, Self::Failure> {
        let Some(users) = self.users.as_ref() else {
            return Ok(false);
        };
        let cache = Arc::clone(&users.lookup.cache);
        Ok(user_has_admin_privileges(caller, users, self.teams.as_ref(), Some(cache)).await)
    }
}

type Resolver = AgentActivityResolver<Arc<ServerAccess>, AgentDatabase, AgentFeatures<AdminReads>>;

pub(crate) struct ReportAgents(pub(crate) Arc<Resolver>);

pub(crate) fn resolver(
    state: &Arc<ServerState>,
    lookup: Option<&Arc<UserLookup>>,
) -> Arc<Resolver> {
    let stores = routed_stores(state);
    let users = lookup.map(|found| LookupUserReads {
        lookup: Arc::clone(found),
        clock: wall_clock(),
        management_ttl: state
            .end_user_identity
            .validation
            .settings
            .cache
            .management_object_ttl,
    });
    let teams = stores.as_ref().map(|db| PostgresTeamReads {
        store: db.read_target().clone(),
    });
    Arc::new(AgentActivityResolver {
        grants: Arc::clone(&state.jwt_team_authorization.agents.access),
        rows: AgentDatabase { stores },
        features: AgentFeatures {
            settings: state.config.sections.management_rbac,
            privileges: AdminReads { users, teams },
        },
    })
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let stores = routed_stores(state);
    let history = Arc::new(SpendLogHistory::default());
    let pages = daily_activity_dependencies(stores.as_ref(), history)
        .ok()
        .map(|dependencies| Arc::new(Pages(dependencies)));
    router::<Arc<ServerAccess>, AgentDatabase, AgentFeatures<AdminReads>, _>(pages)
}
