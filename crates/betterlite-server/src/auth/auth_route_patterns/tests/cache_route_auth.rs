use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::middleware;
use betterlite_config::sections::auth_route_patterns::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use rstest::rstest;
use secrecy::SecretString;
use tower::ServiceExt as _;

use crate::auth::auth_route_patterns::{AuthSettings, stage};
use crate::cache_routes::live::{LiveCache, SlotCache};
use crate::cache_routes::{CacheRoutesState, router as cache_routes_router};

fn protected() -> Router {
    let auth = AuthSettings {
        master_key: Some(SecretString::from("sk-master".to_owned())),
        routes: Settings {
            public_routes: Vec::new(),
        },
    };
    let cache = Arc::new(SlotCache {
        get: || None::<LiveCache>,
        clock: Arc::new(|| 1_700_000_000.0_f64),
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    });
    cache_routes_router(CacheRoutesState { cache })
        .layer(middleware::from_fn_with_state(auth, stage))
}

async fn send(
    router: Router,
    method: &str,
    uri: &str,
    body: &str,
    key: Option<&str>,
) -> (StatusCode, String) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = key {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let request = builder.body(Body::from(body.to_owned())).unwrap();
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[rstest]
#[case::ping("GET", "/cache/ping", "")]
#[case::delete("POST", "/cache/delete", r#"{"keys": ["k1"]}"#)]
#[case::redis_info("GET", "/cache/redis/info", "")]
#[case::flushall("POST", "/cache/flushall", "")]
#[tokio::test]
async fn every_route_refuses_a_request_without_a_key(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] body: &str,
) {
    let (status, text) = send(protected(), method, uri, body, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let actual: JsonValue = serde_json::from_str(&text).unwrap();
    let expected: JsonValue = serde_json::from_str(
        r#"{"error":{"message":"the API key is not valid","type":"auth_error","param":"None","code":"401"}}"#,
    ).unwrap();
    assert_eq!(actual, expected);
}

#[rstest]
#[case::ping("GET", "/cache/ping", "")]
#[case::delete("POST", "/cache/delete", r#"{"keys": ["k1"]}"#)]
#[case::redis_info("GET", "/cache/redis/info", "")]
#[case::flushall("POST", "/cache/flushall", "")]
#[tokio::test]
async fn every_route_refuses_an_invalid_key(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] body: &str,
) {
    let (status, text) = send(protected(), method, uri, body, Some("sk-wrong")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(text.contains("the API key is not valid"));
}

#[rstest]
#[case::ping("GET", "/cache/ping", "", StatusCode::SERVICE_UNAVAILABLE)]
#[case::delete(
    "POST",
    "/cache/delete",
    r#"{"keys": ["k1"]}"#,
    StatusCode::INTERNAL_SERVER_ERROR
)]
#[case::redis_info("GET", "/cache/redis/info", "", StatusCode::SERVICE_UNAVAILABLE)]
#[case::flushall("POST", "/cache/flushall", "", StatusCode::SERVICE_UNAVAILABLE)]
#[tokio::test]
async fn every_route_runs_with_the_master_key(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] body: &str,
    #[case] expected: StatusCode,
) {
    let (status, text) = send(protected(), method, uri, body, Some("sk-master")).await;
    assert_eq!(status, expected);
    assert!(text.contains("Cache not initialized. litellm.cache is None"));
}
