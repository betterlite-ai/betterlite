use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::health_check_entry::HealthCheckEntry;
use betterlite_server_management::model_write_fields::teams::WriterTeamRows;

use crate::health_access_and_connections::connection_state::{
    ConnectionProbe, ConnectionProbeError, EntryProbe, ModelCallAuthorizer, TestConnectionState,
};
use crate::health_access_and_connections::connection_test;
use crate::health_access_and_connections::visibility::HealthRouter;
use crate::state::{ServerState, shared::routed_stores};
use crate::team_access::access::TeamAccess;

pub(super) fn router(
    server: &Arc<ServerState>,
    entry: Option<&Arc<HealthCheckEntry>>,
) -> axum::Router {
    let config = &server.config;
    let timeout = config.sections.health_probe_policy.timeout;
    let probe = entry.map_or_else(
        || -> Arc<dyn ConnectionProbe> { Arc::new(UnavailableConnectionProbe) },
        |entry| -> Arc<dyn ConnectionProbe> {
            Arc::new(EntryProbe {
                entry: Arc::clone(entry),
                timeout,
            })
        },
    );
    let authorizer = routed_stores(server)
        .zip(server.auth_key_validation.user_lookup(server, None))
        .map(|(stores, users)| {
            Arc::new(ModelCallAuthorizer {
                teams: Arc::new(WriterTeamRows { stores }),
                team_access: Arc::new(TeamAccess::from(users)),
            })
        });
    let state = TestConnectionState {
        router: server
            .shared
            .router
            .get()
            .map(|installed| -> Arc<dyn HealthRouter> { installed }),
        probe,
        models: Arc::clone(&server.shared.model_cost.load().catalog),
        policy: config.sections.health_probe_policy.clone(),
        allow_client_side_credentials: config
            .sections
            .request_body_safety
            .allow_client_side_credentials,
        authorizer,
    };
    connection_test::router(state)
}

struct UnavailableConnectionProbe;

#[async_trait]
impl ConnectionProbe for UnavailableConnectionProbe {
    async fn probe(
        &self,
        _params: &JsonObject,
        _mode: Option<&str>,
    ) -> Result<JsonObject, ConnectionProbeError> {
        Err(ConnectionProbeError {
            message: String::from("health check provider adapter is unavailable"),
        })
    }
}
