use axum::Router;
use axum::body::Body;
use axum::extract::Extension;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::routing::get;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{
    assert_empty_forbidden, body_bytes, state_from_yaml, state_with_master_key, upgrade_request,
    with_key_auth,
};
use crate::auth::auth_context_sources::rewrite::RawBodyAvailable;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_route_patterns::{AuthSettings, key_auth::http_auth_stage};

#[rstest]
#[case::media("content-type", "application/json", true)]
#[case::encoding("content-encoding", "gzip", true)]
#[case::form("content-type", "Multipart/Form-Data; boundary=test", false)]
#[tokio::test]
async fn websocket_end_user_header(#[case] name: &str, #[case] value: &str, #[case] allowed: bool) {
    let state = state_from_yaml(&format!(
        "general_settings:\n  master_key: sk-master\n  user_header_name: {name}\n"
    ));
    let route = get(|Extension(identity): Extension<AuthContext>| async move {
        identity.principal.end_user.unwrap().id
    });
    let router = with_key_auth(Router::new().route("/v1/realtime", route), &state);
    let request = upgrade_request("/v1/realtime", &[("api-key", "sk-master"), (name, value)]);
    let response = router.oneshot(request).await.unwrap();
    if allowed {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_bytes(response).await, value.as_bytes());
    } else {
        assert_empty_forbidden(response).await;
    }
}

#[tokio::test]
async fn websocket_fallback_headers() {
    let state = state_with_master_key();
    let settings = AuthSettings {
        master_key: state.config.general_settings.master_key.clone(),
        routes: state.config.sections.auth_route_patterns.clone(),
    };
    let route = get(|headers: HeaderMap| async move {
        let types = headers
            .get_all("content-type")
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(types, ["application/json; charset=utf-8", "text/plain"]);
        assert_eq!(headers.get("content-length").unwrap(), "0");
        assert_eq!(headers.get("content-encoding").unwrap(), "gzip");
        StatusCode::OK
    });
    let router = Router::new()
        .route("/v1/realtime", route)
        .layer(from_fn_with_state(settings, http_auth_stage));
    let request = upgrade_request(
        "/v1/realtime",
        &[
            ("api-key", "sk-master"),
            ("content-type", "application/json; charset=utf-8"),
            ("content-type", "text/plain"),
            ("content-length", "0"),
            ("content-encoding", "gzip"),
        ],
    );
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn key_auth_info_skips_rewrite() {
    let route = get(|raw: Option<Extension<RawBodyAvailable>>| async move {
        assert!(raw.is_none());
        StatusCode::OK
    });
    let router = with_key_auth(
        Router::new().route("/key/info", route),
        &state_with_master_key(),
    );
    let request = Request::get("/key/info")
        .header("authorization", "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}
