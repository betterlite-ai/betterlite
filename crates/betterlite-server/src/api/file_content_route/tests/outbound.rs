use std::collections::BTreeMap;
use std::str::from_utf8;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::get;
use betterlite_config::loader::ConfigLoader;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;

use super::super::open::environment::environment_variables;
use super::support;
use crate::routes::tests::router;
use crate::routes::tests::state_for;

#[tokio::test]
async fn provider_only_stream_uses_team_key_with_global_wildcard() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let source = format!(
        "model_list:\n  - model_name: '*'\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://127.0.0.1:1/v1', api_key: wildcard-secret}}\n  - model_name: team-model\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{address}/v1', api_key: team-secret, timeout: 1}}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap();
    let app = support::production_app(&config);
    let request = support::request(
        "GET",
        "/v1/files/file-1/content",
        Some(r#"{"team_id":"team","models":["team-model"]}"#),
        &[],
        None,
    );
    let (status, _, body) = exchange(
        app,
        request,
        listener,
        Router::new().route("/v1/files/file-1/content", get(team_content)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"team content");
}

async fn exchange(
    app: Router,
    request: Request<Body>,
    listener: TcpListener,
    upstream: Router,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let stop = CancellationToken::new();
    let provider =
        axum::serve(listener, upstream).with_graceful_shutdown(stop.clone().cancelled_owned());
    let receive = async {
        let response = support::read(app.oneshot(request).await.unwrap()).await;
        stop.cancel();
        response
    };
    let (response, served) = timeout(Duration::from_secs(5), async {
        tokio::join!(receive, async { provider.await })
    })
    .await
    .unwrap();
    served.unwrap();
    response
}

async fn team_content(headers: HeaderMap) -> (StatusCode, &'static str) {
    if headers.get("authorization").unwrap().as_bytes() == b"Bearer team-secret" {
        (StatusCode::OK, "team content")
    } else {
        (StatusCode::UNAUTHORIZED, "wrong deployment key")
    }
}

#[rstest::rstest]
#[case::openai("OPENAI", "/v1/files/file-1/content", StatusCode::OK)]
#[case::azure("AZURE", "/azure/v1/files/file-1/content", StatusCode::PARTIAL_CONTENT)]
#[tokio::test]
async fn configured_environment_reaches_provider(
    #[case] provider: &str,
    #[case] path: &str,
    #[case] expected: StatusCode,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = format!(
        "general_settings:\n  master_key: sk-test\nenvironment_variables:\n  {provider}_API_BASE: 'http://{}'\n  {provider}_API_KEY: env-secret\n  AZURE_API_VERSION: '2024-02-01'\n",
        listener.local_addr().unwrap()
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let request = support::request(
        "GET",
        path,
        None,
        &[("authorization", "Bearer sk-test")],
        None,
    );
    let state = state_for(&config);
    // startup's resolve_environment puts environment_variables into the live map, which state_for leaves empty
    let live = environment_variables(&state);
    state
        .shared
        .live_secrets
        .environment
        .lock()
        .await
        .extend(live);
    let upstream = Router::new().fallback(environment_content);
    let (status, headers, body) = exchange(
        router(state, Router::new(), Router::new()),
        request,
        listener,
        upstream,
    )
    .await;
    assert_eq!(status, expected, "{}", from_utf8(&body).unwrap());
    assert_eq!(body, b"environment content");
    assert_eq!(headers.get("x-origin").unwrap(), "configured");
}

async fn environment_content(
    request: Request<Body>,
) -> (StatusCode, [(&'static str, &'static str); 1], &'static str) {
    let headers = request.headers();
    let azure = headers.get("api-key");
    let key = azure.or_else(|| headers.get("authorization")).unwrap();
    assert!(matches!(
        key.to_str().unwrap(),
        "env-secret" | "Bearer env-secret"
    ));
    assert!(request.uri().path().ends_with("/files/file-1/content"));
    let status = if azure.is_some() {
        assert_eq!(request.uri().query(), Some("api-version=2024-02-01"));
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    (status, [("x-origin", "configured")], "environment content")
}

#[rstest::rstest]
#[case::s3("/v1/files/s3://bucket/key/content")]
#[case::gs("/files/gs://bucket/key/content")]
#[case::provider("/azure/v1/files/gs://bucket/key/content")]
#[tokio::test]
async fn cloud_ids_reach_content_rejection(#[case] path: &str) {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("general_settings:\n  master_key: sk-test\n")
    .unwrap();
    let request = support::request(
        "GET",
        path,
        None,
        &[("authorization", "Bearer sk-test")],
        None,
    );
    let response = support::production_app(&config)
        .oneshot(request)
        .await
        .unwrap();
    let (status, _, body) = support::read(response).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "{}",
        from_utf8(&body).unwrap()
    );
    let error = support::error_body(&body);
    assert_eq!(error["error"]["type"], "invalid_request_error");
    assert_eq!(error["error"]["code"], "400");
    assert!(error["error"]["param"].is_null());
}
