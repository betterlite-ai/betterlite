#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp_user_env_routes::ports::UserEnvVarsStore as _;
use secrecy::ExposeSecret as _;
use serde::Deserialize;

use crate::app::mcp::user_routes::Rows;
use crate::app::mcp::user_routes::tests::{ADMIN_USER, Mounted, send};

const ENV_PATH: &str = "/v1/mcp/server/docs/user-env-vars";

#[derive(Deserialize)]
struct Status {
    required: Vec<Spec>,
    missing_count: u32,
}

#[derive(Deserialize)]
struct Spec {
    name: String,
    is_set: bool,
}

fn docs() -> MCPServer {
    serde_json::from_str(r#"{"server_id":"docs","name":"docs","transport":"http","static_headers":{"x-token":"${USER_TOKEN}"},"env_vars":[{"name":"USER_TOKEN","scope":"user"}]}"#).unwrap()
}

// the value a tool call for the master key's user reads through the gateway's 60 second cache
async fn cached_token(mounted: &Mounted, server: &MCPServer) -> Option<String> {
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        "user_id".to_owned(),
        JsonData::String(ADMIN_USER.to_owned()),
    )])))
    .unwrap();
    let upstream = mounted.mcp.upstream.as_ref().unwrap();
    let values = upstream
        .clients
        .environment
        .load_user_env(server, Some(&caller), false)
        .await
        .unwrap();
    values
        .get("USER_TOKEN")
        .map(|value| value.expose_secret().to_owned())
}

async fn status(mounted: &Mounted, method: &str, body: &str) -> Status {
    let answer = send(&mounted.app, method, ENV_PATH, body, StatusCode::OK).await;
    serde_json::from_slice(&answer).unwrap()
}

// LiteLLM drops the (user_id, server_id) entry after each store and clear, so the next tool call reads the database
#[tokio::test]
async fn env_writes_drop_the_gateway_cache_entry() {
    let server = docs();
    let mounted = Mounted::over(server.clone(), None).await;
    let first = status(&mounted, "POST", r#"{"values":{"USER_TOKEN":"first"}}"#).await;
    assert_eq!(first.missing_count, 0);
    assert_eq!(first.required.len(), 1);
    assert!(
        first
            .required
            .iter()
            .all(|spec| spec.name == "USER_TOKEN" && spec.is_set)
    );
    assert_eq!(
        cached_token(&mounted, &server).await.as_deref(),
        Some("first")
    );
    let rows = Rows {
        credentials: Arc::clone(&mounted.mcp.tokens.credentials),
    };
    let ids = ["docs".to_owned(), "absent".to_owned()];
    let bulk = rows.get_user_env_vars_bulk(ADMIN_USER, &ids).await.unwrap();
    let stored: Vec<(&str, Option<&str>)> = bulk
        .iter()
        .map(|(server_id, values)| {
            let token = values.get("USER_TOKEN").map(|value| value.expose_secret());
            (server_id.as_str(), token)
        })
        .collect();
    assert_eq!(stored, [("docs", Some("first"))]);
    let second = status(&mounted, "POST", r#"{"values":{"USER_TOKEN":"second"}}"#).await;
    assert_eq!(second.missing_count, 0);
    assert_eq!(
        cached_token(&mounted, &server).await.as_deref(),
        Some("second")
    );
    let read = status(&mounted, "GET", "").await;
    assert_eq!(read.missing_count, 0);
    let cleared = status(&mounted, "DELETE", "").await;
    assert_eq!(cleared.missing_count, 1);
    assert!(cleared.required.iter().all(|spec| !spec.is_set));
    assert_eq!(cached_token(&mounted, &server).await, None);
    mounted.close().await;
}
