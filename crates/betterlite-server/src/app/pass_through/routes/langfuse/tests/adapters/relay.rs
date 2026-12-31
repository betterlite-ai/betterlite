use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_passthrough::langfuse_passthrough::{LangfuseRelay as _, LangfuseRelayCall};
use futures_util::stream;
use indexmap::IndexMap;
use rstest::rstest;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::super::super::mount_public;
use super::super::loaded;
use super::{SDK_AUTHORIZATION, sdk_request};
use crate::app::pass_through::ports::vertex::RelayAdapter;
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::routes::tests::state_for;

const TARGET: &str = "http://93.184.216.34/api/public/projects";
const ENDPOINT: &str = "api/public/projects";

struct Factory;

#[async_trait]
impl PassThroughRoutes for Factory {
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        assert_eq!(params.endpoint, ENDPOINT);
        assert_eq!(params.target, TARGET);
        assert_eq!(params.custom_headers["authorization"], "Basic upstream");
        assert_eq!(params.custom_headers["host"], "langfuse.example");
        assert_eq!(
            params.query_params,
            Some(IndexMap::from([("page".to_owned(), "2".to_owned())]))
        );
        assert!(params.is_streaming_request.is_none());
        assert!(params.custom_llm_provider.is_none());
        assert!(params.forward_headers.is_none());
        assert!(call.subpath.is_none());
        assert_eq!(call.request.headers()["authorization"], SDK_AUTHORIZATION);
        assert_eq!(team_id(call.auth), Some("blue"));
        Ok(call.response)
    }
}

#[tokio::test]
async fn relay_hands_the_factory_the_route_and_authenticated_call() {
    let adapter = RelayAdapter {
        routes: Arc::new(Factory),
    };
    let mut request = sdk_request();
    let mut headers = HeaderMap::new();
    headers.insert("authorization", HeaderValue::from_static("Basic upstream"));
    headers.insert("host", HeaderValue::from_static("langfuse.example"));
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        "team_id".to_owned(),
        JsonData::String("blue".to_owned()),
    )])))
    .unwrap();
    let mut response = Response::default();
    *response.status_mut() = StatusCode::MULTI_STATUS;
    let reply = adapter
        .relay(LangfuseRelayCall {
            endpoint: ENDPOINT,
            target: TARGET,
            custom_headers: headers,
            query_params: IndexMap::from([("page".to_owned(), "2".to_owned())]),
            request: &mut request,
            response,
            auth: &auth,
        })
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::MULTI_STATUS);
}

#[rstest]
#[case::get(Method::GET)]
#[case::post(Method::POST)]
#[case::put(Method::PUT)]
#[case::delete(Method::DELETE)]
#[case::patch(Method::PATCH)]
#[tokio::test]
async fn public_mount_reaches_the_basic_decoder(#[case] method: Method) {
    let state = state_for(&loaded(
        "general_settings: {master_key: sk-langfuse-master}",
    ));
    let ps = PassThroughState::new(&state).unwrap();
    let app = mount_public(Router::new(), &ps);
    let request = Request::builder()
        .method(method)
        .uri("/langfuse/api/public/projects")
        .header("authorization", "Basic b3JhY2xlLW1hc3Rlcg==")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test(start_paused = true)]
async fn unfinished_upload_times_out_during_explicit_authentication() {
    let config = loaded("general_settings: {master_key: sk-langfuse-master}");
    let ps = PassThroughState::new(&state_for(&config)).unwrap();
    let app = mount_public(Router::new(), &ps);
    let mut request = sdk_request();
    *request.method_mut() = Method::POST;
    *request.body_mut() = Body::from_stream(stream::pending::<Result<Bytes, Infallible>>());
    let response = timeout(Duration::from_secs(31), app.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    assert!(
        str::from_utf8(&bytes)
            .unwrap()
            .contains("request timed out")
    );
}
