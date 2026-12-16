use axum::body::Bytes;
use betterlite_auth::auth_errors::request_state::read_body_deferred;
use betterlite_models::decisions::Json;

use super::{state_with_master_key, upgrade_request};
use crate::auth::auth_route_patterns::key_auth::WebSocketBody;
use crate::virtual_key_auth::intake::Source;

#[tokio::test]
async fn websocket_malformed_json_query_containers_are_private() {
    let path = "/v1/realtime?extra_body=%7B%22azure_ad_token%22%3A%22private%2Dbad%2Dsecret%22";
    let (mut parts, _body) = upgrade_request(path, &[]).into_parts();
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
        Some(&Json::Text("REDACTED".to_owned()))
    );
    assert!(!format!("{parsed:?}").contains("private-bad-secret"));
}

#[tokio::test]
async fn websocket_nested_json_text_at_depth_limit_is_private() {
    let inner = r#"{"azure_ad_token":"private-deep-secret","api_base":"https://api.example"}"#;
    let quoted = serde_json::to_string(inner).unwrap();
    let layers = "{\"layer\":".repeat(14);
    let closers = "}".repeat(14);
    let nested = format!("{layers}{{\"inner\":{quoted}}}{closers}");
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("extra_body", &nested)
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
    let Some(Json::Text(extra_body)) = parsed.body.get("extra_body") else {
        panic!("extra_body stays JSON text");
    };
    assert!(extra_body.contains("\"inner\":\"REDACTED\""));
    assert!(!extra_body.contains("azure_ad_token"));
    assert!(!extra_body.contains("private-deep-secret"));
    assert!(!format!("{parsed:?}").contains("private-deep-secret"));
}
