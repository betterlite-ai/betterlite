use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::model_registration::JsonObject;

use crate::health_access_and_connections::connection_state::{
    ConnectionProbe, ConnectionProbeError, ModelCallAuthorizer, TestConnectionState,
};
use crate::health_access_and_connections::connection_test;
use crate::health_access_and_connections::visibility::HealthRouter;
use crate::state::shared::Shared;

pub(super) fn router(
    config: &betterlite_config::types::Config,
    shared: &Shared,
    router: Option<Arc<dyn HealthRouter>>,
) -> axum::Router {
    let state = TestConnectionState {
        router,
        probe: Arc::new(UnavailableConnectionProbe),
        models: Arc::<ModelCatalog>::clone(&shared.bundled_catalog),
        policy: config.sections.health_probe_policy.clone(),
        allow_client_side_credentials: config
            .sections
            .request_body_safety
            .allow_client_side_credentials,
        authorizer: None::<Arc<ModelCallAuthorizer>>,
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
