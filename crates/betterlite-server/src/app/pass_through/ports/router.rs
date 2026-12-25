use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_auth::model_grant_intersection::enforced::{
    EnforcedRequest, enforced_model_allowlists,
};
use betterlite_auth::model_grant_intersection::sources::GrantSources;
use betterlite_auth::model_grant_intersection::token::GrantToken;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_passthrough::passthrough_openai_routes::socket::{
    AllowlistError, ModelAllowlistPort,
};
use tokio_util::task::TaskTracker;

use crate::state::ServerState;
use crate::state::shared::routed_stores;

// _proxy_model_allowlists: B885's walk over the grant reads common_checks uses, and only the key and team lists without a database
pub struct AllowlistAdapter {
    pub state: Arc<ServerState>,
    pub tasks: TaskTracker,
}

#[async_trait]
impl ModelAllowlistPort for AllowlistAdapter {
    async fn model_allowlists(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Vec<Vec<String>>, AllowlistError> {
        let state = &self.state;
        let ports = if state.model_grant_intersection.database {
            let installed = state.virtual_key_auth.central_ports.install(
                state,
                || routed_stores(state),
                &self.tasks,
            );
            Some(installed.ok_or(AllowlistError::SourcesUnavailable)?)
        } else {
            None
        };
        let sources: Option<&dyn GrantSources> = ports
            .as_ref()
            .map(|installed| installed.collaborators.grants.as_ref());
        let now = SystemTime::from(state.virtual_key_auth.clock.now())
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        let token = GrantToken::of(auth);
        let request = EnforcedRequest {
            token: &token,
            sources,
            now,
        };
        enforced_model_allowlists(request)
            .await
            .map_err(AllowlistError::Intersection)
    }
}
