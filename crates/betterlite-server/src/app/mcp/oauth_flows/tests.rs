#![cfg(test)]

use super::{Base, build_flows, registration};
use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for};
use crate::state::auth_errors::AuthFailureHook;
use async_trait::async_trait;
use betterlite_auth::auth_errors::{
    conversion::{AuthFailure, as_proxy_exception},
    ports::{FailureHookCall, HookError},
};
use betterlite_core::api::request_destination::RequestData;
use betterlite_mcp::{
    gateway_authorize::reply::ConsentPage,
    gateway_dcr::{
        ports::{
            MintProxyCredential as _, ProxyCredentialMintFailure, ReloadUser as _,
            ReloadUserFailure,
        },
        single_use::ClaimOutcome,
        subject_token::{ExchangeSubjectToken as _, RefusalCode},
    },
    idp_token_exchange::AuthorizeSubjectToken as _,
    server_record::MCPServer,
};
use betterlite_server_guardrails::failure_hook::ports::Clock;
use betterlite_server_mcp::mcp::{
    auth_flows::Random as _,
    oauth_root::JwtSigner as _,
    oauth_routes::ports::{
        AuthorizeArgs, FlowError, OauthFlows as _, RegisterArgs, RequestParts, RouteAuth as _,
        TokenArgs,
    },
};
use chrono::{DateTime, FixedOffset, Utc};
use http::{HeaderMap, HeaderValue, StatusCode};
use secrecy::SecretString;
use std::sync::Arc;
use std::time::Duration;

const CURSOR: &str = "cursor://anysphere.cursor-mcp/oauth/callback";

pub(super) struct Refuse {
    pub(super) when: fn(&FailureHookCall<'_>) -> bool,
    pub(super) param: &'static str,
}

#[async_trait]
impl AuthFailureHook for Refuse {
    async fn transform(&self, call: FailureHookCall<'_>) -> Result<Option<AuthFailure>, HookError> {
        Ok((self.when)(&call).then(|| AuthFailure::Http {
            detail: "access forbidden".to_owned(),
            param: Some(self.param.to_owned()),
            status_code: 403,
            invalid_virtual_key: false,
        }))
    }
}

fn api_key_server(method: &str, path: &str) -> (RequestParts, MCPServer) {
    let request = RequestParts {
        method: method.to_owned(),
        uri: format!("https://gateway.test/{path}").parse().unwrap(),
        headers: HeaderMap::new(),
        client_ip: None,
    };
    let server = r#"{"server_id":"docs","name":"Docs","transport":"http","auth_type":"api_key"}"#;
    (request, serde_json::from_str(server).unwrap())
}

fn assert_server_rejection(error: &FlowError) {
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    let detail = serde_json::to_string(&error.detail).unwrap();
    assert!(detail.contains("server_not_oauth2"));
    assert!(detail.contains("Docs"));
}

#[tokio::test]
async fn shared_authorize_rejects_an_api_key_server() {
    let state = state_for(&empty_config());
    let area = McpState::shared(&state);
    let (request, server) = api_key_server("GET", "authorize");
    let args = AuthorizeArgs {
        request: &request,
        server: &server,
        client_id: "client",
        redirect_uri: CURSOR,
        state: "opaque",
        code_challenge: None,
        code_challenge_method: None,
        response_type: Some("code"),
        scope: None,
        ephemeral_dcr_client: None,
    };
    let result = Box::pin(area.oauth.flows.authorize_with_server(args)).await;
    assert_server_rejection(&result.unwrap_err());
}

#[tokio::test]
async fn shared_exchange_rejects_an_api_key_server() {
    let state = state_for(&empty_config());
    let area = McpState::shared(&state);
    let (request, server) = api_key_server("POST", "token");
    let args = TokenArgs {
        request: &request,
        server: &server,
        grant_type: "authorization_code",
        code: Some("code"),
        redirect_uri: Some(CURSOR),
        client_id: "client",
        client_secret: None,
        code_verifier: None,
        refresh_token: None,
        scope: None,
        client_token_endpoint_auth_method: None,
    };
    let result = Box::pin(area.oauth.flows.exchange_token_with_server(args)).await;
    assert_server_rejection(&result.unwrap_err());
}

#[tokio::test]
async fn shared_registration_rejects_an_api_key_server() {
    let state = state_for(&empty_config());
    let area = McpState::shared(&state);
    let (request, server) = api_key_server("POST", "register");
    let args = RegisterArgs {
        request: &request,
        server: &server,
        client_name: Some("client"),
        grant_types: None,
        response_types: None,
        token_endpoint_auth_method: None,
        fallback_client_id: "fallback",
        persist_credentials: false,
        client_redirect_uris: None,
    };
    let result = Box::pin(area.oauth.flows.register_client_with_server(args)).await;
    assert_server_rejection(&result.unwrap_err());
}

#[tokio::test]
async fn config_only_root_uses_live_slots_and_one_guard() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let oauth = &mcp.oauth;
    let root = oauth.root.lock().unwrap().take().unwrap();
    assert!(Arc::ptr_eq(&root.registry, &mcp.core.registry.servers));
    assert!(Arc::ptr_eq(&root.signer.slot, &state.shared.jwt_signer));
    assert_eq!(root.signer.jwks(), None);
    assert!(root.clock.now().timestamp() > 0);
    assert!(Arc::ptr_eq(&root.flows.0, &oauth.flows.0));
    assert!(Arc::ptr_eq(&root.seal_cipher, &oauth.flows.0.auth.cipher));
    assert!(oauth.redirect_allowlists.origins.is_empty());
    assert_eq!(oauth.redirect_allowlists.native_callbacks, [CURSOR]);
    assert_eq!(oauth.flows.0.dcr.http.deadline, Duration::from_secs(600));
    assert_eq!(root.guard.claim("grant", 60).await, ClaimOutcome::First);
    assert_eq!(root.guard.claim("grant", 60).await, ClaimOutcome::Replayed);
    let reload = root.reload_user.reload_user("amy").await;
    assert_eq!(reload, Some(ReloadUserFailure::Unresolvable));
    let mint = root.mint_proxy_credential.mint("amy", None).await;
    assert_eq!(mint.unwrap_err(), ProxyCredentialMintFailure::Unresolvable);
    let grants = &root.subject_tokens;
    let result = grants.exchange("opaque", &root.exchange_context).await;
    let denial = result.unwrap_err();
    assert_eq!(denial.error, RefusalCode::UnsupportedGrantType);
    assert!(!oauth.token_exchange_available);
}

#[tokio::test]
async fn one_redirect_policy_and_timeout_reach_both_flows() {
    let mut config = empty_config();
    let trust = &mut config.sections.mcp_redirect_trust;
    trust.trusted_origins = " HTTPS://Example.org:443/cb, *.Company.COM ".to_owned();
    trust.native_redirect_uris = "App://Host/OAUTH/*,app://host/oauth/*".to_owned();
    config.sections.routing_timeouts.global.explicitly_set = true;
    config.sections.routing_timeouts.global.seconds = 17.0_f64;
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let lists = &mcp.oauth.redirect_allowlists;
    let flows = &mcp.oauth.flows.0;
    assert!(Arc::ptr_eq(lists, &flows.auth.redirect_allowlists));
    assert!(Arc::ptr_eq(lists, &flows.dcr.redirect_allowlists));
    assert_eq!(lists.origins, ["example.org", "*.company.com"]);
    assert_eq!(lists.native_callbacks, [CURSOR, "app://host/oauth/*"]);
    assert_eq!(flows.dcr.http.deadline, Duration::from_secs(17));
    assert_eq!(flows.auth.form.deadline, Duration::from_secs(17));
    let value = serde_json::from_str(r#"["app://host/oauth/cli"]"#).unwrap();
    let uris = mcp.oauth.flows.client_supplied_redirect_uris(Some(&value));
    assert_eq!(uris.unwrap(), ["app://host/oauth/cli"]);
}

fn browser_authorization() -> RequestParts {
    let mut headers = HeaderMap::new();
    headers.insert("x-forwarded-host", HeaderValue::from_static("spoof.test"));
    RequestParts {
        method: "GET".to_owned(),
        uri: "https://gateway.test/v1/mcp/server/oauth/docs/authorize"
            .parse()
            .unwrap(),
        headers,
        client_ip: None,
    }
}

#[tokio::test]
async fn browser_uses_os_tokens_and_renders_the_client() {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-master"));
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let oauth = &mcp.oauth;
    let handle = oauth.tokens.fresh_token();
    assert_eq!(handle.len(), 32);
    assert_ne!(handle, oauth.tokens.fresh_token());
    assert_eq!(oauth.flows.0.auth.entropy.url_safe_token(32).len(), 43);
    let page = oauth.consent_page.render(ConsentPage {
        client_origin: "https://cli.example",
        user_id: "amy",
        teams: &[],
        flow_handle: &handle,
        complete_url: "/authorize/complete",
    });
    assert!(page.contains("https://cli.example"));
    assert!(page.contains(&handle));
    let request = browser_authorization();
    let base = oauth.flows.request_base_url(&request);
    assert_eq!(base, "https://gateway.test");
    let root = oauth.root.lock().unwrap().take().unwrap();
    assert!((root.exchange_context)().is_none());
    let auth = &root.subject_tokens.authorizer;
    let proof = auth.authorize("invalid", &root.exchange_context).await;
    proof.unwrap_err();
    let gateway = &root.route_auth;
    let data = RequestData::new();
    let invalid = gateway.authenticate(&request, "bad\nkey", &data).await;
    let failure = invalid.unwrap_err();
    assert_eq!(as_proxy_exception(&failure).exception().code, "401");
}

struct FixedClock;
impl Clock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::<Utc>::UNIX_EPOCH.fixed_offset()
    }
}

#[tokio::test]
async fn binding_uses_the_injected_flow_clock() {
    let config = empty_config();
    let state = state_for(&config);
    let area = McpState::shared(&state);
    let mut dcr = registration(
        &area.core,
        &config,
        &state.shared,
        &area.oauth.redirect_allowlists,
    );
    dcr.clock = Arc::new(FixedClock);
    let flows = build_flows(
        &area.core,
        &area.identity,
        &area.tokens,
        dcr,
        Arc::<Base>::clone(&area.oauth.base),
    );
    assert_eq!((flows.0.auth.binding.clock)(), DateTime::<Utc>::UNIX_EPOCH);
}

#[tokio::test]
async fn configured_proxy_url_wins_over_the_direct_callback_origin() {
    let mut config = empty_config();
    config.sections.proxy_base_url.proxy_base_url = Some("https://gateway.test/edge/".to_owned());
    config.sections.request_root_paths.server_root_path = "/internal".to_owned();
    let state = state_for(&config);
    let area = McpState::shared(&state);
    let req = RequestParts {
        method: "GET".to_owned(),
        uri: "http://internal.test/authorize".parse().unwrap(),
        headers: HeaderMap::new(),
        client_ip: None,
    };
    assert_eq!(
        area.oauth.flows.request_base_url(&req),
        "https://gateway.test/edge"
    );
}
