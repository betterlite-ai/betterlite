use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::model_write_fields::teams::WriterTeamRows;
use std::time::Duration;

use super::native::Provider;
use crate::health_access_and_connections::connection_state::{
    ConnectionProbe, ConnectionProbeError, EntryProbe, ModelCallAuthorizer, TestConnectionState,
};
use crate::health_access_and_connections::connection_test;
use crate::health_status_routes::state::LiveHealth;
use crate::state::{ServerState, shared::routed_stores};
use crate::team_access::access::TeamAccess;

pub(super) fn router(
    server: &Arc<ServerState>,
    provider: Arc<Provider>,
    live: LiveHealth,
) -> axum::Router {
    let sections = &server.config.sections;
    let safety = &sections.request_body_safety;
    let authorizer = routed_stores(server)
        .zip(server.auth_key_validation.user_lookup(server, None))
        .map(|(stores, users)| {
            Arc::new(ModelCallAuthorizer {
                teams: Arc::new(WriterTeamRows { stores }),
                team_access: Arc::new(TeamAccess::from(users)),
            })
        });
    let state = TestConnectionState {
        router: Some(Arc::new(live)),
        probe: Arc::new(Connection {
            provider,
            timeout: sections.health_probe_policy.timeout,
        }),
        models: Arc::clone(&server.shared.model_cost.load().catalog),
        policy: sections.health_probe_policy.clone(),
        allow_client_side_credentials: safety.allow_client_side_credentials,
        authorizer,
    };
    connection_test::router(state)
}

struct Connection {
    provider: Arc<Provider>,
    timeout: Duration,
}

#[async_trait]
impl ConnectionProbe for Connection {
    async fn probe(
        &self,
        params: &JsonObject,
        mode: Option<&str>,
    ) -> Result<JsonObject, ConnectionProbeError> {
        let mut fields = params.clone();
        let entry =
            self.provider
                .select(&mut fields, mode)
                .map_err(|error| ConnectionProbeError {
                    message: error.to_string(),
                })?;
        EntryProbe {
            entry,
            timeout: self.timeout,
        }
        .probe(&fields, mode)
        .await
    }
}
