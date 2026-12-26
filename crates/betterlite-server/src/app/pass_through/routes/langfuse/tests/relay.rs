use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_passthrough::langfuse_passthrough::{LangfuseRelay as _, LangfuseRelayCall};
use indexmap::IndexMap;

use crate::app::pass_through::ports::vertex::RelayAdapter;
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_route_helpers::routes::PassThroughRoutes;

// the factory arguments the relay handed over, and the answer it gives back
#[derive(Default)]
struct CapturedRoutes {
    params: Mutex<Vec<PassThroughRouteParams>>,
}

#[async_trait]
impl PassThroughRoutes for CapturedRoutes {
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        self.params.lock().unwrap().push(params);
        let mut response = call.response;
        *response.status_mut() = StatusCode::MULTI_STATUS;
        Ok(response)
    }
}

#[tokio::test]
async fn relay_builds_the_route_with_the_query_params_and_returns_its_answer() {
    let captured = Arc::new(CapturedRoutes::default());
    let routes = Arc::clone(&captured);
    let adapter = RelayAdapter { routes };
    let mut request = Request::builder()
        .uri("/langfuse/api/public/projects?page=2")
        .body(Body::empty())
        .unwrap();
    let mut custom_headers = HeaderMap::new();
    custom_headers.insert(
        "authorization",
        HeaderValue::from_static("Basic cGstbGYtb3JhY2xlOnNrLWxmLW9yYWNsZQ=="),
    );
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();

    let response = adapter
        .relay(LangfuseRelayCall {
            endpoint: "api/public/projects",
            target: "https://cloud.langfuse.com/api/public/projects",
            custom_headers,
            query_params: IndexMap::from([("page".to_owned(), "2".to_owned())]),
            request: &mut request,
            response: Response::new(Body::empty()),
            auth: &auth,
        })
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::MULTI_STATUS);
    let recorded = captured.params.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    let params = &recorded[0];
    assert_eq!(params.endpoint, "api/public/projects");
    assert_eq!(
        params.target,
        "https://cloud.langfuse.com/api/public/projects"
    );
    assert_eq!(
        params.custom_headers["authorization"],
        "Basic cGstbGYtb3JhY2xlOnNrLWxmLW9yYWNsZQ=="
    );
    assert_eq!(
        params.query_params,
        Some(IndexMap::from([("page".to_owned(), "2".to_owned())]))
    );
    assert_eq!(params.is_streaming_request, None);
}
