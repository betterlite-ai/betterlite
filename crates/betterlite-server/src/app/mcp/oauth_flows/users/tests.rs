#![cfg(test)]

use super::{Bridge, JsonValue, Keys, Users};
use crate::app::mcp::oauth_flows::tests::Refuse;
use crate::app::mcp::state::McpState;
use crate::app::mcp::tokens::McpTokens;
use crate::routes::tests::{auth_state, empty_config, state_for, state_over};
use crate::shared_ports::tests::support::{AgentDatabase, dead_store};
use crate::state::ServerState;
use crate::state::auth_key_lookup::tests::database;
use crate::virtual_key_auth::ports::{CustomAuth, CustomRequest};
use async_trait::async_trait;
use aws_lc_rs::hmac;
use axum::{Router, body::Body};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_limit_inputs::account::account_limits;
use betterlite_auth::resolved_key::credential::safe_hash_api_key;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_mcp::{
    bridge_mint::finish::BridgeMintReady,
    oauth_identity_binding::{EnforceCall, JsonGet as _, UserCredentialStore as _},
    oauth_state::sealed::{PassthroughCodeParts, seal_passthrough_code},
    server_record::MCPServer,
};
use betterlite_secrets::{error::SecretError, secret_codec::NonceSource};
use betterlite_server_mcp::mcp::{
    auth_flows::{
        BridgeMint as _, IdentityBinding as _, StoredToken, TokenWrite, UserAccess as _,
        UserTokenStore as _,
    },
    dcr_flows::{ClientStore as _, DiscoveryJoin as _},
    oauth_routes::{
        OauthRoutes,
        ports::{OauthFlows as _, RequestParts},
    },
};
use chrono::Utc;
use http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use subtle::ConstantTimeEq as _;
use tower::ServiceExt as _;

const DOCS: &str = r#"{"server_id":"docs","name":"Docs","transport":"http"}"#;

fn signed_cookie(claims: &str) -> HeaderValue {
    let head = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(claims);
    let input = format!("{head}.{payload}");
    let key = hmac::Key::new(hmac::HMAC_SHA256, b"master");
    let signature = URL_SAFE_NO_PAD.encode(hmac::sign(&key, input.as_bytes()).as_ref());
    HeaderValue::from_str(&format!("token={input}.{signature}")).unwrap()
}

fn browser_router(state: &Arc<ServerState>) -> Router {
    let area = McpState::shared(state);
    let tokens = McpTokens::build(&area.core, &area.identity, &state.shared);
    OauthRoutes {
        flows: area.oauth.flows.clone(),
        route_auth: area.oauth.route_auth.clone(),
        sessions: Arc::into_inner(tokens.sessions).unwrap(),
        registry: Arc::clone(&area.core.registry.servers),
        master_key: state.config.general_settings.master_key.clone(),
        clock: Arc::clone(&area.oauth.flows.0.auth.clock),
    }
    .router()
}

#[rstest]
#[case::cookie_only("", None, None)]
#[case::conflict("", None, Some("Bearer sk-other"))]
#[case::preflight("?model_list=foo", Some("Bearer sk-session"), Some("Bearer master"))]
#[case::uppercase_preflight("?model_list=foo", Some("BEARER sk-session"), Some("Bearer master"))]
#[case::after_preflight("", Some("Bearer master"), Some("Bearer sk-session"))]
#[case::parsed_after_preflight("", Some("Basic sk-session"), None)]
#[tokio::test]
async fn browser_failure_hook_matches_the_key_hash_at_denial(
    #[case] query: &str,
    #[case] authorization: Option<&str>,
    #[case] alternate: Option<&str>,
) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("master"));
    if authorization.is_some() && alternate.is_some() {
        config.sections.auth_headers.custom_key_header_name = Some("X-LiteLLM-Api-Key".to_owned());
    }
    let state = state_for(&config);
    *state.auth_errors.hook.lock().unwrap() = Some(Arc::new(Refuse {
        when: |call| {
            let expected = safe_hash_api_key("sk-session");
            account_limits(call.identity)
                .hashed_api_key
                .is_some_and(|hash| bool::from(hash.as_bytes().ct_eq(expected.as_bytes())))
        },
        param: "session",
    }));
    let mut request = Request::get(format!("/v1/mcp/server/oauth/docs/authorize{query}"));
    if let Some(value) = authorization {
        request = request.header(header::AUTHORIZATION, value);
    } else {
        let cookie = signed_cookie(r#"{"login_method":"sso","key":"sk-session"}"#);
        request = request.header(header::COOKIE, cookie);
    }
    if let Some(value) = alternate {
        request = request.header("x-litellm-api-key", value);
    }
    let response = browser_router(&state)
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

struct EmptyCredential;

#[async_trait]
impl CustomAuth for EmptyCredential {
    async fn authenticate(&self, request: CustomRequest<'_>) -> Result<JsonData, AuthFailure> {
        assert!(
            request
                .api_key
                .is_some_and(|key| key.expose_secret().is_empty())
        );
        Ok(JsonData::Object(BTreeMap::new()))
    }
}

#[rstest]
#[case::empty("")]
#[case::unrecognized_scheme("BEARER sk-session")]
#[tokio::test]
async fn empty_authorization_reaches_custom_auth_before_oauth_validation(
    #[case] authorization: &str,
) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("master"));
    let mut state = state_for(&config);
    Arc::get_mut(&mut state).unwrap().virtual_key_auth.custom = Some(Arc::new(EmptyCredential));
    let request = Request::get("/v1/mcp/server/oauth/docs/authorize")
        .header(header::AUTHORIZATION, authorization)
        .body(Body::empty())
        .unwrap();
    let response = browser_router(&state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn revoked_cookie_key_blocks_a_signed_unexpired_session() {
    let fixture = database().await;
    let mut config = empty_config();
    config.sections.database_urls.config_url = Some(fixture.options.url.clone());
    config.general_settings.master_key = Some(SecretString::from("master"));
    let live = auth_state(&config);
    let client = live.shared.db.as_ref().unwrap().session().await.unwrap();
    let hash = safe_hash_api_key("sk-session");
    client.batch_execute(&format!(r#"INSERT INTO "LiteLLM_UserTable" (user_id) VALUES ('amy');
        INSERT INTO "LiteLLM_VerificationToken" (token,user_id,models) VALUES ('{hash}','amy','{{}}')"#)).await.unwrap();
    let cookie = signed_cookie(
        r#"{"login_method":"sso","user_id":"amy","exp":4102444800,"key":"sk-session"}"#,
    );
    let req = RequestParts {
        method: "GET".to_owned(),
        uri: "/authorize".parse().unwrap(),
        headers: HeaderMap::from_iter([(header::COOKIE, cookie)]),
        client_ip: None,
    };
    let before = McpState::shared(&live);
    let users = &before.oauth.flows.0.auth.users;
    assert_eq!(users.session_user_id(&req).await.as_deref(), Some("amy"));
    client
        .batch_execute(r#"DELETE FROM "LiteLLM_VerificationToken""#)
        .await
        .unwrap();
    drop(client);
    drop(before);
    drop(live);
    let revoked = auth_state(&config);
    let after = McpState::shared(&revoked);
    assert_eq!(
        after.oauth.flows.0.auth.users.session_user_id(&req).await,
        None
    );
    drop(after);
    drop(revoked);
    fixture.close_async().await.unwrap();
}

#[rstest]
#[case::database_key("sk-session", None)]
#[case::local_token("blob", Some("amy"))]
#[tokio::test]
async fn missing_reader_only_rejects_database_session_keys(
    #[case] key: &str,
    #[case] expected: Option<&str>,
) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("master"));
    let stores = RoutedStores::writer_only(Arc::new(dead_store()));
    let state = state_over(&config, Some(stores));
    let mcp = McpState::shared(&state);
    let users = &mcp.oauth.flows.0.auth.users;
    let cookie = signed_cookie(&format!(
        r#"{{"login_method":"sso","user_id":"amy","exp":4102444800,"key":"{key}"}}"#
    ));
    let request = RequestParts {
        method: "GET".to_owned(),
        uri: "/authorize".parse().unwrap(),
        headers: HeaderMap::from_iter([(header::COOKIE, cookie)]),
        client_ip: None,
    };
    assert_eq!(users.session_user_id(&request).await.as_deref(), expected);
}

#[tokio::test]
async fn session_requires_a_signed_ui_cookie_and_gateway_keys_are_checked_separately() {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("master"));
    let state = state_for(&config);
    let users = &McpState::shared(&state).oauth.flows.0.auth.users;
    let mut req = RequestParts {
        method: "GET".to_owned(),
        uri: "/authorize".parse().unwrap(),
        headers: HeaderMap::new(),
        client_ip: None,
    };
    assert_eq!(users.session_user_id(&req).await, None);
    assert!(!users.uses_gateway_credential(&req).await);
    let cookie = signed_cookie(r#"{"login_method":"sso","user_id":"amy","exp":4102444800}"#);
    req.headers.insert(header::COOKIE, cookie);
    assert_eq!(users.session_user_id(&req).await.as_deref(), Some("amy"));
    let unknown = HeaderValue::from_static("Bearer sk-unknown");
    req.headers.insert(header::AUTHORIZATION, unknown);
    assert!(users.uses_gateway_credential(&req).await);
    let authorization = users.authorize_credential_user(&req, "docs");
    assert_eq!(Box::pin(authorization).await, None);
    assert_eq!(users.extract_user_id(&req).await, None);
    let permission = users.can_store_credential(&req, Some("amy"), "docs");
    assert!(!Box::pin(permission).await);
    let access = users.user_can_reach("amy", "docs").await.unwrap_err();
    assert_eq!(access.status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn binding_requires_identity_before_any_store() {
    let mut config = empty_config();
    config.general_settings.cipher.signing_key = Some(SecretString::from("salt"));
    let state = state_for(&config);
    let flows = &McpState::shared(&state).oauth.flows;
    let auth = &flows.0.auth;
    let server: MCPServer = serde_json::from_str(DOCS).unwrap();
    let mut resolved = auth.join.ensure_endpoints(&server).await.unwrap();
    assert_eq!(resolved.fields.server_id, "docs");
    let parts = PassthroughCodeParts {
        mcp_server_id: "another",
        client_id: "cli",
        client_secret: None,
        token_endpoint_auth_method: None,
        upstream_code: "raw",
    };
    let code = seal_passthrough_code(&parts, auth.cipher.as_ref());
    let result = flows.redeem_passthrough_code(Some(&code), &server, None);
    assert_eq!(result.unwrap_err().status, StatusCode::BAD_REQUEST);
    let raw = r#"{"issuer":"http://127.0.0.1:0","audiences":["docs"],"mode":"enforce"}"#;
    resolved.fields.oauth_identity_binding = Some(serde_json::from_str(raw).unwrap());
    let call = EnforceCall {
        server: &resolved,
        id_token: None,
        grant_type: "authorization_code",
        litellm_user_id: Some("amy"),
        refresh_ownership: None,
        expected_nonce: Some("expected"),
    };
    let denied = auth.binding.enforce_oauth_identity_binding(&call).await;
    assert_eq!(denied.unwrap_err().server_id, "docs");
    let refresh = auth.bridge.prepare_refresh(&server, None).await;
    assert_eq!(refresh.unwrap_err().status, 500);
    let policy = resolved.fields.oauth_identity_binding.as_ref().unwrap();
    let binding = &auth.binding.binding;
    let keys = Keys { policy, binding };
    let metadata = keys.get_json("discovery").await.unwrap();
    let json = r#"{"jwks_uri":"http://127.0.0.1:0"}"#;
    assert_eq!(metadata, serde_json::from_str::<JsonValue>(json).unwrap());
    keys.get_json(&policy.issuer).await.unwrap_err();
}

#[tokio::test]
async fn credential_and_cache_keep_the_identity_proof() {
    let db = AgentDatabase::start().await;
    let mut config = empty_config();
    config.general_settings.cipher.signing_key = Some(SecretString::from("salt"));
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&config, Some(stores));
    let mcp = McpState::shared(&state);
    let auth = &mcp.oauth.flows.0.auth;
    assert!(!auth.users.user_can_reach("missing", "docs").await.unwrap());
    let refresh = SecretString::from("refresh");
    let write = TokenWrite {
        user_id: "amy",
        server: &serde_json::from_str(DOCS).unwrap(),
        token: &StoredToken {
            access_token: &SecretString::from("access"),
            refresh_token: Some(&refresh),
            expires_in: Some(3600),
            scopes: Some(vec!["read".to_owned()]),
        },
        identity_binding_proof: Some("proof"),
    };
    auth.tokens.store(&write).await.unwrap();
    auth.tokens.warm_cache(&write).await.unwrap();
    let binding = mcp.tokens.binding.as_ref();
    let remote = binding.oauth_credential("amy", "docs").await.unwrap();
    let saved = remote.unwrap();
    assert!(saved.refresh_token.is_some());
    assert_eq!(saved.identity_binding_proof.as_deref(), Some("proof"));
    let cache = &mcp.tokens.caches.legacy;
    let cached = cache.get_token("amy", "docs").await.unwrap();
    assert_eq!(cached.access_token, "access");
    assert!(cached.refresh_token.is_none() && cached.scopes.is_empty());
    assert_eq!(cached.identity_binding_proof.as_deref(), Some("proof"));
    drop(mcp);
    drop(state);
    db.close().await;
}

fn master_token_request() -> RequestParts {
    let key = HeaderValue::from_static("Bearer sk-master");
    RequestParts {
        headers: HeaderMap::from_iter([(header::AUTHORIZATION, key)]),
        method: "POST".to_owned(),
        uri: "/token".parse().unwrap(),
        client_ip: None,
    }
}

#[tokio::test]
async fn registered_server_access_for_admin_and_reloaded_user() {
    let db = AgentDatabase::start().await;
    db.run(r#"INSERT INTO "LiteLLM_UserTable" (user_id,user_role) VALUES ('amy','proxy_admin')"#)
        .await;
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-master"));
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&config, Some(stores));
    let mcp = McpState::shared(&state);
    let registry = &mcp.core.registry;
    let data = r#"{"docs":{"url":"https://docs.test","transport":"http","allow_all_keys":true}}"#;
    let servers = serde_json::from_str(data).unwrap();
    let loaded = registry.load_servers_from_config(&servers, None).await;
    loaded.unwrap();
    let declared = &registry.config_servers;
    let server = declared.read().unwrap().values().next().unwrap().clone();
    let id = &server.fields.server_id;
    let flows = &mcp.oauth.flows.0;
    assert!(flows.dcr.store.is_config_declared(id));
    let users = &flows.auth.users;
    assert!(users.user_can_reach("amy", id).await.unwrap());
    assert!(!users.user_can_reach("amy", "missing").await.unwrap());
    let req = master_token_request();
    let admin = users.extract_user_id(&req).await;
    assert_eq!(admin.as_deref(), Some("default_user_id"));
    assert_eq!(
        Box::pin(users.authorize_credential_user(&req, id)).await,
        admin
    );
    assert!(Box::pin(users.can_store_credential(&req, None, id)).await);
    let bridge = &flows.auth.bridge;
    let ready = bridge.prepare_mint(&req, &server, None).await.unwrap();
    assert_bridge_tokens(users, &ready, &server);
    drop(mcp);
    drop(state);
    db.close().await;
}

fn assert_bridge_tokens(users: &Users, ready: &BridgeMintReady, server: &MCPServer) {
    let bridge = Bridge {
        users: users.clone(),
        nonces: Nonces(AtomicU8::new(0)),
    };
    let grant =
        serde_json::from_str(r#"{"access_token":"upstream","refresh_token":"renew"}"#).unwrap();
    let body = bridge.finish_mint(ready, server, &grant, Utc::now());
    let minted = body.unwrap();
    assert!(minted.expires_in > 0);
    assert!(minted.refresh_token.is_some());
    assert_eq!(bridge.nonces.0.load(Ordering::Relaxed), 2);
}

struct Nonces(AtomicU8);
impl NonceSource for Nonces {
    fn fill(&self, nonce: &mut [u8]) -> Result<(), SecretError> {
        nonce.fill(self.0.fetch_add(1, Ordering::Relaxed));
        Ok(())
    }
}
