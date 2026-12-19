use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::to_bytes;
use axum::extract::Request;
use axum::http::HeaderValue;
use betterlite_server_ops::prometheus_auth_middleware::{
    MetricsAuthError, MetricsAuthenticator, metrics_router,
};
use serde::Deserialize;

use crate::auth::failures::stage_failure_response;
use crate::state::ServerState;
use crate::virtual_key_auth::authorize;

const MAX_AUTH_ERROR_BYTES: usize = 0x0001_0000;
const AZURE_API_KEY: &str = "api-key";

pub(crate) struct VirtualKey(pub(crate) Arc<ServerState>);

#[derive(Deserialize)]
struct Rejection {
    error: Reason,
}

#[derive(Deserialize)]
struct Reason {
    message: String,
}

#[async_trait]
impl MetricsAuthenticator for VirtualKey {
    async fn authenticate(&self, mut request: Request) -> Result<Request, MetricsAuthError> {
        request.extensions_mut().insert(Arc::clone(&self.0));
        // PrometheusAuthMiddleware passes "" for a missing Azure key. Even empty,
        // that argument wins over the remaining provider headers in get_api_key.
        let supplied = request.headers().contains_key(AZURE_API_KEY);
        request
            .headers_mut()
            .entry(AZURE_API_KEY)
            .or_insert_with(|| HeaderValue::from_static(""));
        let master = self.0.config.general_settings.master_key.clone();
        let result = Box::pin(authorize(
            Arc::clone(&self.0),
            master,
            request,
            stage_failure_response,
        ))
        .await;
        let denied = match result {
            Ok(mut authenticated) => {
                if !supplied {
                    authenticated.headers_mut().remove(AZURE_API_KEY);
                }
                return Ok(authenticated);
            }
            Err(denied) => denied,
        };
        // Use the public error after auth hooks and redaction, including early denials.
        let status = denied.response.status();
        let body = to_bytes(denied.response.into_body(), MAX_AUTH_ERROR_BYTES).await;
        let message = body
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Rejection>(&bytes).ok())
            .map_or_else(|| status.to_string(), |rejection| rejection.error.message);
        Err(MetricsAuthError { message })
    }
}

pub(crate) fn mount(router: Router, state: &ServerState) -> Router {
    let callbacks = &state.config.sections.callback_settings.callbacks;
    if !callbacks.iter().any(|name| name == "prometheus") {
        return router;
    }
    let registry = &state.shared.prometheus_registry;
    let folder = registry.multiprocess_dir();
    match metrics_router(Arc::clone(registry), folder) {
        Ok(scrape) => router.merge(scrape),
        Err(error) => {
            tracing::error!(%error, ?folder, "cannot mount Prometheus metrics");
            router
        }
    }
}
