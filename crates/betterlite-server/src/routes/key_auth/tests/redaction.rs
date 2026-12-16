use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::StatusCode;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_errors::request_state::read_body_deferred;
use betterlite_auth::auth_key_validation::ValidationFailure;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use serde::Deserialize;

use super::{
    assert_empty_forbidden, body_bytes, state_with_master_key, upgrade_request, upgrade_response,
};
use crate::auth::auth_route_patterns::key_auth::WebSocketBody;
use crate::virtual_key_auth::intake::Source;
use crate::virtual_key_auth::ports::{CustomAuth, CustomRequest};

struct UserEchoAuth;

#[async_trait]
impl CustomAuth for UserEchoAuth {
    async fn authenticate(&self, request: CustomRequest<'_>) -> Result<JsonData, AuthFailure> {
        let user_id = match request.body.get("user") {
            Some(Json::Text(text)) => text.clone(),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => String::new(),
        };
        let fields = BTreeMap::from([
            (
                "api_key".to_owned(),
                JsonData::String("custom-key".to_owned()),
            ),
            ("user_id".to_owned(), JsonData::String(user_id)),
        ]);
        Ok(JsonData::Object(fields))
    }
}

struct VectorStoreEchoAuth;

#[async_trait]
impl CustomAuth for VectorStoreEchoAuth {
    async fn authenticate(&self, request: CustomRequest<'_>) -> Result<JsonData, AuthFailure> {
        let vector_store_id = request.body.get("vector_store_id");
        let vector_store_ids = request.body.get("vector_store_ids");
        let fields = BTreeMap::from([
            (
                "api_key".to_owned(),
                JsonData::String("custom-key".to_owned()),
            ),
            (
                "user_id".to_owned(),
                JsonData::String(format!("{vector_store_id:?}|{vector_store_ids:?}")),
            ),
        ]);
        Ok(JsonData::Object(fields))
    }
}

#[derive(Deserialize)]
struct EchoedUser {
    user_id: Option<String>,
}

#[tokio::test]
async fn websocket_bracket_prefixed_user_id_reaches_custom_auth() {
    let mut state = state_with_master_key();
    let port: Arc<dyn CustomAuth> = Arc::new(UserEchoAuth);
    Arc::get_mut(&mut state)
        .expect("the state is unshared")
        .virtual_key_auth
        .custom = Some(port);
    let response = upgrade_response(
        &state,
        "/v1/realtime?model=blue&user=%5Balice%5D",
        &[("sec-websocket-protocol", "openai-insecure-api-key.sk-other")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let echoed: EchoedUser = serde_json::from_slice(&body_bytes(response).await).unwrap();
    assert_eq!(echoed.user_id.as_deref(), Some("[alice]"));
}

#[tokio::test]
async fn websocket_query_vector_store_id_wins_over_path() {
    let mut state = state_with_master_key();
    let port: Arc<dyn CustomAuth> = Arc::new(VectorStoreEchoAuth);
    Arc::get_mut(&mut state)
        .expect("the state is unshared")
        .virtual_key_auth
        .custom = Some(port);
    let response = upgrade_response(
        &state,
        "/openai/vector_stores/vs_path/files?model=blue&vector_store_id=vs_query",
        &[("sec-websocket-protocol", "openai-insecure-api-key.sk-other")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let echoed: EchoedUser = serde_json::from_slice(&body_bytes(response).await).unwrap();
    assert_eq!(
        echoed.user_id.as_deref(),
        Some(r#"Some(Text("vs_query"))|Some(List([Text("vs_path")]))"#)
    );
}

#[tokio::test]
async fn websocket_over_depth_extra_body_with_banned_field_is_forbidden() {
    let levels = 130_usize;
    let nested = format!("{}0{}", "[".repeat(levels), "]".repeat(levels));
    let deep = format!(r#"{{"api_base":"https://evil.example","sibling":{nested}}}"#);
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("extra_body", &deep)
        .append_pair("model", "blue")
        .finish();
    let response = upgrade_response(
        &state_with_master_key(),
        &format!("/v1/realtime?{query}"),
        &[("api-key", "sk-master")],
    )
    .await;
    assert_empty_forbidden(response).await;
}

#[tokio::test]
async fn websocket_duplicate_metadata_extra_body_is_preserved_but_hidden_in_debug() {
    let original = r#"{"metadata":{"langsmith_api_key":"private-duplicate"},"metadata":{}}"#;
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("extra_body", original)
        .finish();
    let path = format!("/v1/realtime?{query}");
    let (mut parts, _body) = upgrade_request(&path, &[]).into_parts();
    parts.extensions.insert(WebSocketBody {
        model: "blue".to_owned(),
    });
    let state = state_with_master_key();
    let mut source = Source {
        parts: &parts,
        bytes: &Bytes::new(),
        state: &state,
    };
    let parsed = read_body_deferred(&mut source).await.unwrap();
    assert_eq!(
        parsed.body.get("extra_body"),
        Some(&Json::Text(original.to_owned()))
    );
    let deferred_debug = format!("{parsed:?}");
    assert!(deferred_debug.contains("extra_body"));
    assert!(!deferred_debug.contains("private-duplicate"));
    let failure = ValidationFailure {
        source: Box::new(AuthFailure::Other {
            message: "denied".to_owned(),
            param: None,
        }),
        identity: None,
        request_data: parsed.body,
    };
    let failure_debug = format!("{failure:?}");
    assert!(failure_debug.contains("extra_body"));
    assert!(!failure_debug.contains("private-duplicate"));
}
