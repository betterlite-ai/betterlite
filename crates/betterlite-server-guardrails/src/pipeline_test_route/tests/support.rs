use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use betterlite_auth::auth_identity::records::Principal;
use tower::ServiceExt as _;

use crate::guardrails::pipeline_executor::executor::PipelineExecutor;
use crate::guardrails::pipeline_executor::tests::support::Harness;
use crate::pipeline_test_route::router::{InstalledExecutor, PipelineTestState, router};
use betterlite_server_base::auth_context::AuthContext;

pub(super) struct Reply {
    pub(super) status: StatusCode,
    pub(super) body: String,
}

// what startup installed: the harness executor, or nothing before the hooks service starts
pub(super) struct Installed(pub(super) Option<Arc<PipelineExecutor>>);

impl InstalledExecutor for Installed {
    fn executor(&self) -> Option<Arc<PipelineExecutor>> {
        self.0.clone()
    }
}

pub(super) fn state(harness: &Harness) -> PipelineTestState {
    PipelineTestState {
        executor: Arc::new(Installed(Some(Arc::new(harness.executor())))),
    }
}

pub(super) async fn call(state: PipelineTestState, caller: &Principal, body: &str) -> Reply {
    let application = router(state);
    let mut request = Request::builder()
        .method(Method::POST)
        .uri("/policies/test-pipeline")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .expect("request");
    request.extensions_mut().insert(AuthContext {
        principal: caller.clone(),
    });
    let response = application.oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    Reply {
        status,
        body: String::from_utf8(bytes.to_vec()).expect("utf8"),
    }
}
