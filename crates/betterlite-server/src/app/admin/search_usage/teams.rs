use std::sync::Arc;

use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::{TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_server_mcp::search_tool_routes::state::{PortFuture, TeamObjectLookup};

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

// _team_object_from_db: get_team_object over the auth path's own lookup, so the list shares its cache and read throttle
pub(super) struct CentralTeams {
    pub(super) state: Arc<ServerState>,
}

impl TeamObjectLookup for CentralTeams {
    fn team_object<'call>(
        &'call self,
        team_id: &'call str,
        _caller: &'call UserAPIKeyAuth,
    ) -> PortFuture<'call, LiteLLMTeamTableCachedObj, TeamLookupError> {
        Box::pin(async move {
            let state = &self.state;
            let tracker = &state.shared.http.tracker;
            let installed = state.virtual_key_auth.central_ports.install(
                state,
                || cli_writer_store(state),
                tracker,
            );
            // the ports fail only when their in-memory caches cannot be made, so no team source is left to read
            let ports = installed.ok_or(TeamLookupError::NoDatabase)?;
            let request = TeamRequest {
                team_id,
                source: TeamSource::CacheThenDatabase,
                team_id_upsert: false,
            };
            get_team_object(&ports.team_lookup, request).await
        })
    }
}
