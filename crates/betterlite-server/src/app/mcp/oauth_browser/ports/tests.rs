#![cfg(test)]

use std::sync::Arc;

use axum::http::{HeaderMap, StatusCode, header};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_mcp::gateway_dcr::ports::{
    ConsentTeam, LookupConsentTeams as _, LookupServerReachability as _, ReloadUserFailure,
};
use betterlite_mcp::gateway_dcr::single_use::ClaimBackend as _;
use betterlite_models::decisions::Json;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_server_mcp::mcp::{
    auth_flows::{StoredToken, TokenWrite, UserTokenStore as _},
    oauth_browser::ports::{
        CredentialRead as _, ReadFailure, RedirectTrust as _, SessionReader as _,
    },
    oauth_routes::ports::RequestParts,
};
use secrecy::SecretString;

use super::{Claims, Reachability, Redirects};
use crate::app::mcp::oauth_browser::tests::{config, login};
use crate::app::mcp::oauth_flows::gateway::claim_authority;
use crate::app::mcp::oauth_flows::users::Users;
use crate::app::mcp::state::McpState;
use crate::proxy_logging::v3_limiter::tests::support::redis_cache;
use crate::routes::tests::{state_for, state_over};
use crate::shared_ports::tests::support::{AgentDatabase, standalone_cache};

fn callback() -> RequestParts {
    RequestParts {
        method: "GET".to_owned(),
        uri: "https://gateway.test/callback".parse().unwrap(),
        headers: HeaderMap::new(),
        client_ip: None,
    }
}

#[tokio::test]
async fn request_snapshots_share_the_same_claim_records() {
    let first = Claims(Arc::new(claim_authority(None)));
    let second = first.clone();
    assert_eq!(first.read("flow").await.unwrap(), None);
    assert_eq!(first.increment("flow", 60).await.unwrap(), 1);
    assert_eq!(second.read("flow").await.unwrap(), Some(1));
    assert_eq!(second.increment("flow", 60).await.unwrap(), 2);
}

#[tokio::test]
async fn independent_mounts_share_redis_claims() {
    let fixture = RedisFixture::start().await.unwrap();
    let redis = redis_cache(&fixture).await;
    let first = Claims(Arc::new(claim_authority(Some(&redis))));
    let second = Claims(Arc::new(claim_authority(Some(&redis))));
    assert_eq!(first.read("flow").await.unwrap(), None);
    assert_eq!(first.increment("flow", 60).await.unwrap(), 1);
    assert_eq!(second.read("flow").await.unwrap(), Some(1));
    assert_eq!(second.increment("flow", 60).await.unwrap(), 2);
}

#[tokio::test]
async fn redis_failure_does_not_fall_back_to_local_claims() {
    let (redis, _refused) = standalone_cache().await;
    let claims = Claims(Arc::new(claim_authority(Some(&redis))));
    claims.increment("flow", 60).await.unwrap_err();
    claims.read("flow").await.unwrap_err();
}

#[tokio::test]
async fn session_reader_requires_a_signed_cookie() {
    let state = state_for(&config());
    let mcp = McpState::shared(&state);
    let flows = &mcp.oauth.flows;
    let mut parts = callback();
    assert_eq!(flows.session_user_id(&parts).await, None);
    parts
        .headers
        .insert(header::COOKIE, login("sk-browser-session"));
    assert_eq!(flows.session_user_id(&parts).await.as_deref(), Some("amy"));
    parts
        .headers
        .insert(header::COOKIE, "token=invalid".parse().unwrap());
    assert_eq!(flows.session_user_id(&parts).await, None);
}

#[tokio::test]
async fn callback_trust_preserves_the_status_and_error_description() {
    let mut settings = config();
    settings.sections.mcp_redirect_trust.trusted_origins = "app.example.com".to_owned();
    settings.sections.mcp_redirect_trust.native_redirect_uris = "myapp://host/oauth/*".to_owned();
    let state = state_for(&settings);
    let mcp = McpState::shared(&state);
    let redirects = Redirects {
        base: Arc::clone(&mcp.oauth.base),
        allowlists: Arc::clone(&mcp.oauth.redirect_allowlists),
    };
    let parts = callback();
    redirects
        .validate(&parts, "https://gateway.test/cb")
        .unwrap();
    redirects
        .validate(&parts, "http://localhost:9000/cb")
        .unwrap();
    redirects
        .validate(&parts, "https://app.example.com/cb")
        .unwrap();
    redirects
        .validate(&parts, "myapp://host/oauth/finish")
        .unwrap();
    let denied = redirects
        .validate(&parts, "http://app.example.com/cb")
        .unwrap_err();
    assert_eq!(denied.status, StatusCode::BAD_REQUEST);
    let malformed = redirects
        .validate(&parts, "https://app.example.com/cb#extra")
        .unwrap_err();
    assert_eq!(malformed.status, StatusCode::BAD_REQUEST);
    let detail = r#"{"error":"invalid_request","error_description":"redirect_uri must not contain a URL fragment (#...)."}"#;
    assert_eq!(
        malformed.detail,
        serde_json::from_str::<Json>(detail).unwrap()
    );
}

#[tokio::test]
async fn missing_database_cannot_supply_a_token_or_grant_access() {
    let state = state_for(&config());
    let mcp = McpState::shared(&state);
    let flows = &mcp.oauth.flows;
    assert!(matches!(
        flows.credential("amy", "docs").await,
        Err(ReadFailure::NoDatabase)
    ));
    let access = Reachability {
        flows: flows.clone(),
        failure: Arc::default(),
    };
    assert!(!access.reachable("amy", "docs").await);
    assert_eq!(
        access.failure.get().unwrap().status,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let users = &flows.0.auth.users;
    assert_eq!(
        users.consent_teams("amy").await,
        Err(ReloadUserFailure::Unresolvable)
    );
    assert_eq!(
        Users(None).consent_teams("amy").await,
        Err(ReloadUserFailure::Unavailable)
    );
}

#[tokio::test]
async fn browser_reads_the_user_credential_written_by_the_oauth_flow() {
    let db = AgentDatabase::start().await;
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&config(), Some(stores));
    let mcp = McpState::shared(&state);
    let flows = &mcp.oauth.flows;
    let write = TokenWrite {
        user_id: "amy",
        server: &serde_json::from_str(r#"{"server_id":"docs","name":"Docs","transport":"http"}"#)
            .unwrap(),
        token: &StoredToken {
            access_token: &SecretString::from("access"),
            refresh_token: None,
            expires_in: Some(3600),
            scopes: None,
        },
        identity_binding_proof: Some("proof"),
    };
    flows.0.auth.tokens.store(&write).await.unwrap();
    let saved = flows.credential("amy", "docs").await.unwrap().unwrap();
    assert_eq!(saved.identity_binding_proof.as_deref(), Some("proof"));
    assert!(flows.credential("ben", "docs").await.unwrap().is_none());
    db.store().pool.unwrap().close();
    assert!(matches!(
        flows.credential("amy", "docs").await,
        Err(ReadFailure::Failed)
    ));
    drop(mcp);
    drop(state);
    db.close().await;
}

#[tokio::test]
async fn consent_and_reachability_use_the_active_user_and_live_registry() {
    let db = AgentDatabase::start().await;
    db.run(r#"INSERT INTO "LiteLLM_TeamTable" (team_id,team_alias) VALUES ('writers','Writers');
        INSERT INTO "LiteLLM_UserTable" (user_id,user_role,teams) VALUES ('amy','proxy_admin','{writers}')"#).await;
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&config(), Some(stores));
    let mcp = McpState::shared(&state);
    let flows = &mcp.oauth.flows;
    let teams = flows.0.auth.users.consent_teams("amy").await.unwrap();
    assert_eq!(
        teams,
        [ConsentTeam {
            team_id: "writers".to_owned(),
            team_alias: Some("Writers".to_owned())
        }]
    );
    let registry = &mcp.core.registry;
    let data = r#"{"docs":{"url":"https://docs.test","transport":"http","allow_all_keys":true}}"#;
    let servers = serde_json::from_str(data).unwrap();
    registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    let configured = &registry.config_servers;
    let server = configured.read().unwrap().values().next().unwrap().clone();
    let access = Reachability {
        flows: flows.clone(),
        failure: Arc::default(),
    };
    assert!(access.reachable("amy", &server.fields.server_id).await);
    assert!(!access.reachable("amy", "missing").await);
    assert!(!access.reachable("ben", &server.fields.server_id).await);
    assert!(access.failure.get().is_none());
    drop(mcp);
    drop(state);
    db.close().await;
}
