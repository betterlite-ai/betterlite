#![cfg(test)]

use std::io;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_mcp::oauth_metadata_cache::{CacheFill, CacheKey, TTL_SECONDS};
use futures_util::stream;
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use tokio::time::{Instant, timeout};
use tower::ServiceExt as _;

use crate::app::mcp::mount_public;
use crate::routes::tests::{empty_config, router, state_for, state_over};
use crate::shared_ports::tests::support::{AgentDatabase, refused_port};

pub(super) fn configured() -> Config {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-master"));
    config.general_settings.cipher.signing_key = Some(SecretString::from("salt"));
    config
}

async fn public_routes() -> Router {
    let state = state_for(&configured());
    let servers: JsonValue = serde_json::from_str(
        r#"{"docs":{"url":"https://docs.test/mcp","transport":"http","auth_type":"oauth2",
        "oauth2_flow":"authorization_code","client_id":"docs-client",
        "authorization_url":"https://idp.test/authorize",
        "token_url":"https://idp.test/token","scopes":["read"]}}"#,
    )
    .unwrap();
    state
        .shared
        .mcp_registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    mount_public(Router::new(), &state)
}

async fn get(routes: &Router, path: &str) -> Response {
    let request = Request::get(path)
        .header(header::HOST, "gateway.test")
        .body(Body::empty())
        .unwrap();
    routes.clone().oneshot(request).await.unwrap()
}

fn post(path: &str, data: &'static str) -> Request<Body> {
    Request::post(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(data))
        .unwrap()
}

async fn text(response: Response) -> String {
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn byok_wins_at_the_app_root() {
    let routes = router(state_for(&configured()), Router::new(), Router::new());
    let response = get(&routes, "/.well-known/oauth-authorization-server").await;
    assert_eq!(response.status(), StatusCode::OK);
    let document = text(response).await;
    assert!(document.contains("/v1/mcp/oauth/authorize"));
    assert!(!document.contains("registration_endpoint"));
}

#[tokio::test]
async fn passthrough_uses_shared_cache() {
    let state = state_for(&configured());
    let refused = refused_port();
    let url = format!("http://{}/mcp", refused.address);
    let servers: JsonValue = serde_json::from_str(&format!(
        r#"{{"docs":{{"server_id":"d1","url":"{url}","transport":"http",
        "auth_type":"true_passthrough","dcr_bridge":false}}}}"#
    ))
    .unwrap();
    let registry = &state.shared.mcp_registry;
    registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    let routes = mount_public(Router::new(), &state);
    let key = CacheKey {
        server_id: "d1".to_owned(),
        resource_url: url.clone(),
    };
    let document = format!(r#"{{"resource":"{url}"}}"#);
    let fill = CacheFill {
        payload: Some(serde_json::from_str(&document).unwrap()),
        ttl_seconds: TTL_SECONDS,
    };
    let cache = &registry.oauth_metadata;
    assert!(cache.store(&key, cache.generation("d1"), fill, Instant::now()));
    let reply = get(&routes, "/.well-known/oauth-protected-resource/mcp/docs").await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(text(reply).await, document);
}

#[rstest]
#[case::byok(
    "/.well-known/oauth-authorization-server",
    r#""token_endpoint":"http://gateway.test/v1/mcp/oauth/token""#
)]
#[case::issuer(
    "/.well-known/oauth-authorization-server/v1/mcp/oauth",
    r#""issuer":"http://gateway.test/v1/mcp/oauth""#
)]
#[case::byok_resource(
    "/v1/mcp/oauth/protected-resource",
    r#""authorization_servers":["http://gateway.test/v1/mcp/oauth"]"#
)]
#[case::openid(
    "/.well-known/openid-configuration",
    r#""authorization_endpoint":"http://gateway.test/docs/authorize""#
)]
#[case::jwks("/.well-known/jwks.json", r#"{"keys":[]}"#)]
#[case::named(
    "/.well-known/oauth-authorization-server/docs",
    r#""issuer":"http://gateway.test/docs""#
)]
#[case::standard(
    "/.well-known/oauth-authorization-server/mcp/docs",
    r#""issuer":"http://gateway.test/mcp/docs""#
)]
#[case::legacy(
    "/.well-known/oauth-authorization-server/docs/mcp",
    r#""issuer":"http://gateway.test/docs/mcp""#
)]
#[case::root(
    "/.well-known/oauth-protected-resource",
    r#""resource":"http://gateway.test""#
)]
#[case::aggregate(
    "/.well-known/oauth-protected-resource/mcp",
    r#""resource":"http://gateway.test/mcp""#
)]
#[case::aggregate_issuer(
    "/.well-known/oauth-authorization-server/mcp",
    r#""issuer":"http://gateway.test/mcp""#
)]
#[case::resource(
    "/.well-known/oauth-protected-resource/mcp/docs",
    r#""resource":"http://gateway.test/mcp/docs""#
)]
#[case::legacy_resource(
    "/.well-known/oauth-protected-resource/docs/mcp",
    r#""resource":"http://gateway.test/docs/mcp""#
)]
#[tokio::test]
async fn discovery_needs_no_key(#[case] path: &str, #[case] field: &str) {
    let routes = public_routes().await;
    let response = get(&routes, path).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = text(response).await;
    assert!(body.contains(field), "{body}");
}

#[rstest]
#[case::byok(
    "/.well-known/oauth-authorization-server/edge/v1/mcp/oauth",
    "https://public.test/api/v1/mcp/oauth"
)]
#[case::prefix(
    "/.well-known/oauth-authorization-server/tenant/v1/mcp/oauth",
    "https://public.test/tenant/v1/mcp/oauth"
)]
#[case::aggregate(
    "/.well-known/oauth-authorization-server/edge/mcp",
    "https://public.test/api/mcp"
)]
#[tokio::test]
async fn suffix_and_prefix_share_origin(#[case] path: &str, #[case] expected: &str) {
    #[derive(Deserialize)]
    struct Metadata {
        issuer: String,
    }

    let mut config = configured();
    let roots = &mut config.sections.request_root_paths;
    roots.server_root_path = "/edge".to_owned();
    roots.server_root_paths = vec![" /tenant/ ".to_owned(), "/edge".to_owned()];
    config.sections.proxy_base_url.proxy_base_url =
        Some("https://public.test/api/?query".to_owned());
    let routes = mount_public(Router::new(), &state_for(&config));
    let response = get(&routes, path).await;
    assert_eq!(response.status(), StatusCode::OK);
    let metadata: Metadata = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(metadata.issuer, expected);
}

#[rstest]
#[case::byok("/v1/mcp/oauth/token", "code")]
#[case::root("/token", "client_id")]
#[case::named("/docs/token", "client_id")]
#[case::revoke("/revoke", "token")]
#[tokio::test]
async fn public_forms_reach_validation(#[case] path: &str, #[case] missing: &str) {
    let routes = public_routes().await;
    let response = routes
        .oneshot(post(path, "grant_type=authorization_code"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        text(response)
            .await
            .contains(&format!(r#"["body","{missing}"]"#))
    );
}

#[rstest]
#[case::byok("/v1/mcp/oauth/token")]
#[case::introspection("/introspect")]
#[tokio::test(start_paused = true)]
async fn stalled_forms_time_out(#[case] path: &str) {
    let routes = mount_public(Router::new(), &state_for(&configured()));
    let stream = stream::pending::<Result<String, io::Error>>();
    let request = post(path, "").map(|_body| Body::from_stream(stream));
    let start = Instant::now();
    let reply = timeout(Duration::from_secs(31), routes.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(start.elapsed(), Duration::from_secs(30));
}

#[tokio::test]
async fn introspection_checks_key_first() {
    let routes = public_routes().await;
    let wrong_method = get(&routes, "/introspect").await;
    assert_eq!(wrong_method.status(), StatusCode::METHOD_NOT_ALLOWED);
    let denied = routes
        .clone()
        .oneshot(post("/introspect", ""))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    assert!(text(denied).await.contains(r#""type":"auth_error""#));
    let mut request = post("/introspect?trace=1", "token=opaque");
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer sk-master".parse().unwrap());
    let response = routes.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(text(response).await, r#"{"active":false}"#);
}

#[tokio::test]
async fn unknown_virtual_key_is_denied() {
    let db = AgentDatabase::start().await;
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&configured(), Some(stores));
    let routes = mount_public(Router::new(), &state);
    let mut request = post("/introspect", "token=opaque");
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer sk-invalid".parse().unwrap());
    let response = routes.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    drop(state);
    db.close().await;
}

#[tokio::test]
async fn middleware_passes_the_caller() {
    use axum::extract::Extension;
    use axum::middleware::from_fn_with_state;
    use axum::routing::post as post_route;
    use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

    let state = state_for(&configured());
    let routes = Router::new()
        .route(
            "/introspect",
            post_route(|_: Extension<UserAPIKeyAuth>| async { StatusCode::NO_CONTENT }),
        )
        .route("/token", post_route(|| async { StatusCode::ACCEPTED }))
        .route_layer(from_fn_with_state(state, super::key_for_introspection));
    let denied = routes
        .clone()
        .oneshot(post("/introspect", ""))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let mut request = post("/introspect", "token=opaque");
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer sk-master".parse().unwrap());
    let allowed = routes.clone().oneshot(request).await.unwrap();
    assert_eq!(allowed.status(), StatusCode::NO_CONTENT);
    let public = routes.oneshot(post("/token", "")).await.unwrap();
    assert_eq!(public.status(), StatusCode::ACCEPTED);
}
