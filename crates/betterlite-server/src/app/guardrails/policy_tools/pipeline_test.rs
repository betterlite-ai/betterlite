mod error;

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::response::Response;
use axum::routing::post;
use betterlite_server_guardrails::pipeline_test_route::router::{
    PipelineTestState, router as pipeline_test_routes,
};
use tokio::sync::OnceCell;
use tower::ServiceExt as _;

use self::error::PipelineForwardError;
use crate::proxy_logging::state::ProxyLogging;
use crate::proxy_logging::stream_guardrails::stream_parts;

// callbacks::start installs the hooks service's executor after the routes mount, so B3247's router is built at the first request
struct PipelineForward {
    logging: Arc<ProxyLogging>,
    built: OnceCell<Router>,
}

pub(super) fn routes(logging: Arc<ProxyLogging>) -> Router {
    let forward = Arc::new(PipelineForward {
        logging,
        built: OnceCell::new(),
    });
    Router::new()
        .route("/policies/test-pipeline", post(forward_request))
        .with_state(forward)
}

async fn forward_request(
    State(forward): State<Arc<PipelineForward>>,
    request: Request,
) -> Result<Response, PipelineForwardError> {
    let parts = stream_parts(&forward.logging).ok_or(PipelineForwardError::NotInstalled)?;
    let pipeline_router = forward
        .built
        .get_or_init(|| async {
            pipeline_test_routes(PipelineTestState {
                executor: Arc::clone(&parts.pipelines.executor),
                tool_calls: Arc::clone(&parts.pipelines.tool_calls),
            })
        })
        .await;
    let Ok(response) = pipeline_router.clone().oneshot(request).await;
    Ok(response)
}
