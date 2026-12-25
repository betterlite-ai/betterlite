#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::settings::JsonValue;
use serde_json::json;
use tokio::sync::Mutex as AsyncMutex;
use tower::ServiceExt as _;

use super::{Fakes, body_text, fixtures, state_with_general, value};
use crate::config_fields::{ConfigFieldState, routes};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;

const UPDATE_BODY: &str = r#"{"field_name": "max_parallel_requests", "field_value": 7, "config_type": "general_settings"}"#;
const DELETE_BODY: &str =
    r#"{"config_type": "general_settings", "field_name": "max_parallel_requests"}"#;
const ADMIN_PRINCIPAL: &str = r#"{"principal_type": "human", "subject": "admin-user", "roles": ["platform_admin"], "auth_method": "api_key"}"#;

fn admin_context() -> AuthContext {
    let principal: Principal =
        serde_json::from_str(ADMIN_PRINCIPAL).expect("a proxy admin principal");
    AuthContext { principal }
}

fn mount(fakes: Fakes, state: ProxyConfigState) -> Router {
    let overlay = fakes.overlay;
    let fields = ConfigFieldState {
        config: Arc::new(AsyncMutex::new(state)),
        database: Some(fakes.database),
        runtime: Arc::new(fakes.runtime),
        plugins: Arc::new(fakes.plugins),
        audit: Arc::new(fakes.sink),
    };
    routes(fields, Arc::new(overlay))
}

fn request(method: &str, uri: &str, body: &str, auth: Option<AuthContext>) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::from(body.to_owned()))
        .expect("a request");
    if let Some(context) = auth {
        request.extensions_mut().insert(context);
    }
    request
}

#[tokio::test]
async fn update_answers_the_upserted_row() {
    let response = mount(fixtures(), state_with_general("{}"))
        .oneshot(request(
            "POST",
            "/config/field/update",
            UPDATE_BODY,
            Some(admin_context()),
        ))
        .await
        .expect("the route answers");
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_text(response).await;
    let written: BTreeMap<String, JsonValue> = serde_json::from_str(&body).expect("the row body");
    assert_eq!(written.get("param_name"), Some(&json!("general_settings")));
    assert_eq!(
        written.get("param_value"),
        Some(&value(r#"{"max_parallel_requests": 7}"#))
    );
}

#[tokio::test]
async fn update_without_a_caller_answers_401() {
    let response = mount(fixtures(), state_with_general("{}"))
        .oneshot(request("POST", "/config/field/update", UPDATE_BODY, None))
        .await
        .expect("the route answers");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn delete_answers_the_upserted_row() {
    let fakes = fixtures();
    fakes
        .rows
        .set("general_settings", value(r#"{"max_parallel_requests": 5}"#));
    let response = mount(fakes, state_with_general("{}"))
        .oneshot(request(
            "POST",
            "/config/field/delete",
            DELETE_BODY,
            Some(admin_context()),
        ))
        .await
        .expect("the route answers");
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_text(response).await;
    let written: BTreeMap<String, JsonValue> = serde_json::from_str(&body).expect("the row body");
    assert_eq!(written.get("param_name"), Some(&json!("general_settings")));
    assert_eq!(written.get("param_value"), Some(&value("{}")));
}

#[tokio::test]
async fn info_answers_the_declared_field() {
    let state = state_with_general(r#"{"max_parallel_requests": 5}"#);
    let response = mount(fixtures(), state)
        .oneshot(request(
            "GET",
            "/config/field/info?field_name=max_parallel_requests",
            "",
            Some(admin_context()),
        ))
        .await
        .expect("the route answers");
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_text(response).await;
    let info: BTreeMap<String, JsonValue> = serde_json::from_str(&body).expect("the info body");
    assert_eq!(
        info.get("field_name"),
        Some(&json!("max_parallel_requests"))
    );
    assert_eq!(info.get("field_value"), Some(&json!(5_i32)));
}

#[tokio::test]
async fn info_answers_400_for_an_unknown_field() {
    let response = mount(fixtures(), state_with_general("{}"))
        .oneshot(request(
            "GET",
            "/config/field/info?field_name=not_a_field",
            "",
            Some(admin_context()),
        ))
        .await
        .expect("the route answers");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_text(response).await,
        r#"{"detail":{"error":"Invalid field=not_a_field passed in."}}"#
    );
}

#[tokio::test]
async fn list_answers_the_whole_catalog() {
    let response = mount(fixtures(), state_with_general("{}"))
        .oneshot(request(
            "GET",
            "/config/list?config_type=general_settings",
            "",
            Some(admin_context()),
        ))
        .await
        .expect("the route answers");
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_text(response).await;
    let listed: Vec<JsonValue> = serde_json::from_str(&body).expect("the list body");
    assert_eq!(listed.len(), 40);
}

#[tokio::test]
async fn list_refuses_another_config_type() {
    let response = mount(fixtures(), state_with_general("{}"))
        .oneshot(request(
            "GET",
            "/config/list?config_type=litellm_settings",
            "",
            Some(admin_context()),
        ))
        .await
        .expect("the route answers");
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body_text(response).await,
        r#"{"detail":"Input should be 'general_settings'"}"#
    );
}
