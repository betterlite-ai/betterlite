#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::extract::{Query, State};
use axum::http::header::LOCATION;
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::transport_error::TransportError;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::{HttpPrometheusError, HttpPrometheusTransport};
use crate::prometheus_query::transport::{
    MAX_RESPONSE_BYTES, QUERY_TIMEOUT, QueryRequest, Transport as _,
};

const PROMETHEUS_BODY: &str = r#"{"status":"success","data":{"resultType":"matrix","result":[{"metric":{"primary_model":"gpt-4o"},"values":[[1724000000,"3.9"]]}]}}"#;
const PROMETHEUS_ERROR: &str = r#"{"status":"error","errorType":"bad_data","error":"invalid parameter \"query\": parse error"}"#;
const OVER_LIMIT_BODY: &str = "0123456789";

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: Method,
    path: String,
    params: BTreeMap<String, String>,
}

#[derive(Clone)]
struct Fixture {
    status: StatusCode,
    body: &'static str,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

impl Fixture {
    fn answering(status: StatusCode, body: &'static str) -> Self {
        Self {
            status,
            body,
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

async fn answer(
    State(fixture): State<Fixture>,
    method: Method,
    uri: Uri,
    Query(params): Query<BTreeMap<String, String>>,
) -> (StatusCode, &'static str) {
    fixture
        .requests
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(RecordedRequest {
            method,
            path: uri.path().to_owned(),
            params,
        });
    (fixture.status, fixture.body)
}

async fn serve(fixture: Fixture) -> (String, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/api/v1/query", get(answer))
        .with_state(fixture);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{address}/api/v1/query"), tasks)
}

async fn redirect_with_query(uri: Uri) -> Response {
    let location = match uri.query() {
        Some(query) => format!("/redirected?{query}"),
        None => "/redirected".to_owned(),
    };
    (StatusCode::FOUND, [(LOCATION, location)]).into_response()
}

async fn serve_redirecting(fixture: Fixture) -> (String, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/api/v1/query", get(redirect_with_query))
        .route("/redirected", get(answer))
        .with_state(fixture);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{address}/api/v1/query"), tasks)
}

fn transport() -> HttpPrometheusTransport {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    HttpPrometheusTransport {
        client: ProxiedClient::outbound(&policy).unwrap(),
    }
}

fn request(url: String, params: Vec<(&'static str, String)>) -> QueryRequest {
    QueryRequest {
        url,
        params,
        timeout: QUERY_TIMEOUT,
        max_response_bytes: MAX_RESPONSE_BYTES,
    }
}

#[tokio::test]
async fn http_transport_sends_the_query_params() {
    let fixture = Fixture::answering(StatusCode::OK, PROMETHEUS_BODY);
    let (url, mut tasks) = serve(fixture.clone()).await;
    let body = transport()
        .get(request(
            url,
            vec![
                (
                    "query",
                    "litellm_deployment_successful_fallbacks_total[24h]".to_owned(),
                ),
                ("time", "1724000000".to_owned()),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(body, PROMETHEUS_BODY.as_bytes());
    let requests = fixture.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, Method::GET);
    assert_eq!(requests[0].path, "/api/v1/query");
    assert_eq!(
        requests[0].params.get("query").map(String::as_str),
        Some("litellm_deployment_successful_fallbacks_total[24h]")
    );
    assert_eq!(
        requests[0].params.get("time").map(String::as_str),
        Some("1724000000")
    );
    tasks.shutdown().await;
}

#[tokio::test]
async fn http_transport_follows_a_redirect_to_the_query_target() {
    let fixture = Fixture::answering(StatusCode::OK, PROMETHEUS_BODY);
    let (url, mut tasks) = serve_redirecting(fixture.clone()).await;
    let body = transport()
        .get(request(
            url,
            vec![
                (
                    "query",
                    "litellm_deployment_successful_fallbacks_total[24h]".to_owned(),
                ),
                ("time", "1724000000".to_owned()),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(body, PROMETHEUS_BODY.as_bytes());
    let requests = fixture.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, Method::GET);
    assert_eq!(requests[0].path, "/redirected");
    assert_eq!(
        requests[0].params.get("query").map(String::as_str),
        Some("litellm_deployment_successful_fallbacks_total[24h]")
    );
    assert_eq!(
        requests[0].params.get("time").map(String::as_str),
        Some("1724000000")
    );
    tasks.shutdown().await;
}

#[tokio::test]
async fn http_transport_returns_an_error_body() {
    let fixture = Fixture::answering(StatusCode::BAD_REQUEST, PROMETHEUS_ERROR);
    let (url, mut tasks) = serve(fixture).await;
    let body = transport()
        .get(request(url, vec![("query", "up[24h]".to_owned())]))
        .await
        .unwrap();
    assert_eq!(body, PROMETHEUS_ERROR.as_bytes());
    tasks.shutdown().await;
}

#[tokio::test]
async fn http_transport_refuses_a_body_over_the_limit() {
    let fixture = Fixture::answering(StatusCode::OK, OVER_LIMIT_BODY);
    let (url, mut tasks) = serve(fixture).await;
    let mut at_limit = request(url.clone(), Vec::new());
    at_limit.max_response_bytes = OVER_LIMIT_BODY.len();
    let body = transport().get(at_limit).await.unwrap();
    assert_eq!(body, OVER_LIMIT_BODY.as_bytes());
    let over_limit_bytes = OVER_LIMIT_BODY.len().checked_sub(1).unwrap();
    let mut over_limit = request(url, Vec::new());
    over_limit.max_response_bytes = over_limit_bytes;
    let error = transport().get(over_limit).await.unwrap_err();
    match error {
        HttpPrometheusError::BodyLimit { limit, source } => {
            assert_eq!(limit, over_limit_bytes);
            assert!(matches!(
                source,
                TransportError::BodyTooLarge { limit: inner } if inner == limit
            ));
        }
        other @ (HttpPrometheusError::Url(_) | HttpPrometheusError::Transport(_)) => {
            panic!("expected the body limit error, got {other:?}");
        }
    }
    tasks.shutdown().await;
}

#[tokio::test]
async fn http_transport_names_a_bad_url() {
    let error = transport()
        .get(request("not a url".to_owned(), Vec::new()))
        .await
        .unwrap_err();
    assert!(matches!(error, HttpPrometheusError::Url(_)));
}

#[tokio::test]
async fn http_transport_names_a_transport_failure() {
    let error = transport()
        .get(request(
            "ftp://127.0.0.1/api/v1/query".to_owned(),
            Vec::new(),
        ))
        .await
        .unwrap_err();
    assert!(matches!(error, HttpPrometheusError::Transport(_)));
}
