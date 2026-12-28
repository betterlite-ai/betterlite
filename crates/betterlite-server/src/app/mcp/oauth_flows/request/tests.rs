#![cfg(test)]

use super::take_router;
use crate::app::mcp::oauth_flows::tests::Refuse;
use crate::app::mcp::state::McpState;
use crate::auth::failures::stage_failure_response;
use crate::routes::tests::{empty_config, state_for, state_over};
use crate::shared_ports::tests::support::{AgentDatabase, refused_port};
use crate::state::ServerState;
use crate::state::auth_errors::AuthFailureHook;
use crate::state::jwt_provisioning::build::build;
use crate::virtual_key_auth::{
    RouteScope, authenticate,
    ports::{CustomAuth, CustomRequest},
};
use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{ConnectInfo, State},
    middleware::{Next, from_fn_with_state},
    response::Response,
};
use betterlite_auth::auth_backend_dispatch::ports::{
    AuthBackend, AuthError, AuthenticatedKey, RequestContext,
};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_errors::ports::{FailureHookCall, HookError};
use betterlite_auth::auth_read::table::AuthReadError;
use betterlite_auth::auth_team_lookup::ports::{StoreAnswer, TeamStore, TeamStoreError};
use betterlite_auth::source_auth::source_identity;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_failures::deadline::{DbLookupDeadlineExceeded, DbLookupError};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_guardrails::mcp_jwt_signer::{JwtSigner, signer_settings::SignerOptions};
use betterlite_http_fixture::{
    reply::reply,
    server::{Serving, serve},
};
use betterlite_mcp::gateway_authorize::contract::native_client_auth_contract;
use betterlite_mcp::gateway_dcr::{
    contracts::{GATEWAY_DCR_CLIENT_ID_PREFIX, TOKEN_EXCHANGE_GRANT_TYPE},
    models::GatewayDcrClient,
    sealed::seal,
};
use betterlite_models::decisions::Json;
use betterlite_server_base::auth_context::master_key_context;
use betterlite_server_base::middleware::request_root_paths::RequestRootPath;
use form_urlencoded::Serializer;
use futures_util::stream;
use http::{Request, StatusCode, header, request::Builder};
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{collections::BTreeMap, io, net::SocketAddr, sync::Arc, time::Duration};
use tokio::time::{Instant, timeout};
use tower::ServiceExt as _;

const TEAM: &str = "x-litellm-team-id";
const SUBJECT: &str = include_str!("../../../../state/jwt_auth/fixtures/token.txt");
const DOCUMENT: &str = "/.well-known/openid-configuration";
const MASTER: &str = "sk-master";

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    token_endpoint: String,
    jwks_uri: Option<String>,
}

fn app(state: &Arc<ServerState>) -> Router {
    let area = McpState::shared(state);
    take_router(&area.oauth).unwrap()
}

#[tokio::test]
async fn shared_state_yields_one_authorization_router() {
    let state = state_for(&empty_config());
    let area = McpState::shared(&state);
    let router = app(&state);
    assert!(take_router(&area.oauth).is_none());
    let request = Request::get(format!("https://gateway.test{DOCUMENT}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        discovery(&router, request).await.issuer,
        "https://gateway.test"
    );
}

async fn discovery(router: &Router, request: Request<Body>) -> Discovery {
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[rstest]
#[case::metadata(DOCUMENT)]
#[case::keys("/.well-known/jwks.json")]
#[tokio::test(start_paused = true)]
async fn discovery_never_waits_for_a_pending_body(#[case] path: &str) {
    let state = state_for(&empty_config());
    let pending = stream::pending::<Result<String, io::Error>>();
    let request = Request::get(path)
        .header(header::HOST, "gateway.test")
        .body(Body::from_stream(pending))
        .unwrap();
    let reply = timeout(Duration::from_secs(1), app(&state).oneshot(request)).await;
    assert_eq!(reply.unwrap().unwrap().status(), StatusCode::OK);
}

#[rstest]
#[case::introspection("/introspect")]
#[case::named_server("/.well-known/token")]
#[tokio::test(start_paused = true)]
async fn stalled_forms_stop_at_the_deadline(#[case] path: &str) {
    let state = state_for(&empty_config());
    let pending = stream::pending::<Result<String, io::Error>>();
    let request = Request::post(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from_stream(pending))
        .unwrap();
    let router = app(&state);
    let start = Instant::now();
    let reply = timeout(Duration::from_secs(31), router.oneshot(request)).await;
    assert_eq!(
        reply.unwrap().unwrap().status(),
        StatusCode::REQUEST_TIMEOUT
    );
    assert_eq!(start.elapsed(), Duration::from_secs(30));
}

#[rstest]
#[case::configured(None, "https://gateway.test/edge")]
#[case::stashed(Some("/tenant"), "https://gateway.test/tenant")]
#[case::bare(Some(""), "https://gateway.test")]
#[tokio::test]
async fn discovery_uses_the_effective_request_root(
    #[case] root: Option<&str>,
    #[case] expected: &str,
) {
    let mut config = empty_config();
    config.sections.request_root_paths.server_root_path = "/edge".to_owned();
    config.sections.trusted_network.use_x_forwarded_for = true;
    config.sections.trusted_network.mcp_trusted_proxy_ranges = Some(vec!["10.0.0.0/8".to_owned()]);
    let state = state_for(&config);
    let router = app(&state);
    let key = JwtSigner::new(
        &SignerOptions::default(),
        &BTreeMap::new(),
        state.shared.http.client.clone(),
    )
    .unwrap();
    state.shared.jwt_signer.set(Arc::new(key));
    let mut req = Request::get(format!("https://gateway.test{DOCUMENT}"))
        .header("x-forwarded-host", "spoof.test")
        .extension(ConnectInfo("203.0.113.1:80".parse::<SocketAddr>().unwrap()))
        .body(Body::empty())
        .unwrap();
    if let Some(prefix) = root {
        req.extensions_mut()
            .insert(RequestRootPath(prefix.to_owned()));
    }
    let metadata = discovery(&router, req).await;
    assert_eq!(metadata.issuer, expected);
    assert_eq!(metadata.token_endpoint, format!("{expected}/token"));
    assert_eq!(
        metadata.jwks_uri.unwrap(),
        format!("{expected}/.well-known/jwks.json")
    );
}

fn ingress(builder: Builder) -> Builder {
    builder
        .extension(ConnectInfo("10.0.0.1:80".parse::<SocketAddr>().unwrap()))
        .header(header::HOST, "private.test")
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", "public.test")
        .header("x-forwarded-port", "4443")
        .header("x-forwarded-for", "203.0.113.1")
}

#[derive(Clone, Copy)]
enum TeamCase {
    Standard,
    Enforce,
    Fallback,
}

fn configure_exchange(config: &mut Config, jwks_url: String, teams: TeamCase) {
    let sections = &mut config.sections;
    sections.auth_backend_dispatch.enable_jwt_auth.0 = true;
    // The configuration enables database-backed dispatch. state_over supplies the actual pool.
    sections.database_urls.config_url = Some(SecretString::from("postgresql://localhost:1/test"));
    sections.jwt_verification.audience = Some("litellm-proxy".to_owned());
    sections.jwt_keys.public_key_url = Some(jwks_url);
    sections.jwt_team_authorization.enforce_rbac = false;
    sections.jwt_settings.scopes.team_model_access = matches!(teams, TeamCase::Enforce);
    let claim_fallback = matches!(teams, TeamCase::Fallback);
    let field = claim_fallback.then(|| "sub".to_owned());
    sections.jwt_settings.teams.team_id_jwt_field = field.clone();
    sections.jwt_settings.claims.org_alias_jwt_field = field;
    sections.jwt_settings.routing.team_claim_fallback = claim_fallback;
    sections.jwt_settings.claims.user_id_jwt_field = Some("sub".to_owned());
    sections.jwt_settings.routing.fallback_to_db_teams = true;
    sections
        .jwt_settings
        .routes
        .team_allowed_routes
        .push("/token".to_owned());
    sections.trusted_network.use_x_forwarded_for = true;
    sections.trusted_network.mcp_trusted_proxy_ranges = Some(vec!["10.0.0.0/8".to_owned()]);
}

fn exchange_app(
    db: &AgentDatabase,
    jwks_url: String,
    teams: TeamCase,
) -> (Arc<ServerState>, Router, String) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from(MASTER));
    config.general_settings.cipher.signing_key = Some(SecretString::from("signing"));
    configure_exchange(&mut config, jwks_url, teams);
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&config, Some(stores));
    assert!(!state.shared.proxy_logging.premium_user());
    let area = McpState::shared(&state);
    assert!(area.oauth.token_exchange_available);
    let cipher = &area.oauth.flows.0.dcr.decryptor;
    let client = GatewayDcrClient {
        redirect_uris: vec!["https://app.test/callback".to_owned()],
        iat: 1_600_000_000,
    };
    let id = seal(GATEWAY_DCR_CLIENT_ID_PREFIX, &client, cipher).unwrap();
    (state, take_router(&area.oauth).unwrap(), id)
}

async fn exchange(router: &Router, client: &str, team: &str, resource: &str) -> Response {
    let encoded = Serializer::new(String::new())
        .append_pair("grant_type", TOKEN_EXCHANGE_GRANT_TYPE)
        .append_pair("client_id", client)
        .append_pair("resource", resource)
        .append_pair("subject_token_type", "urn:ietf:params:oauth:token-type:jwt")
        .append_pair("subject_token", SUBJECT)
        .finish();
    let request = ingress(Request::post("/token"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(TEAM, team)
        .body(Body::from(encoded))
        .unwrap();
    router.clone().oneshot(request).await.unwrap()
}

#[derive(Deserialize)]
struct Exchanged {
    team_id: String,
    user_id: String,
}

async fn issued_team(response: Response) -> String {
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let body: Exchanged = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body.user_id, "user-1");
    body.team_id
}

fn signing_keys() -> Serving {
    let key = include_str!("../../../../state/jwt_auth/fixtures/key.json");
    let body = format!(r#"{{"keys":[{key}]}}"#);
    serve(
        reply("200 OK", &[("content-type", "application/json")], &body),
        Duration::ZERO,
    )
    .unwrap()
}

struct AliasTimeout;

#[async_trait]
impl TeamStore for AliasTimeout {
    async fn find_team(&self, team_id: &str, _use_writer: bool) -> StoreAnswer<Option<JsonData>> {
        if team_id == "Red" {
            return Ok(None);
        }
        assert_eq!(team_id, "team-1");
        let deadline = DbLookupDeadlineExceeded {
            lookup: "team".to_owned(),
            deadline_seconds: 1.0,
            cause: None,
        };
        let read = AuthReadError::Lookup(DbLookupError::Deadline(deadline));
        Err(TeamStoreError::Read(Box::new(read)))
    }
    async fn find_by_alias(&self, _alias: &str) -> StoreAnswer<Vec<JsonData>> {
        panic!("the alias is cached")
    }
    async fn find_access_group(&self, _id: &str, _writer: bool) -> StoreAnswer<Option<JsonData>> {
        panic!("team selection failed before access groups")
    }
}

#[tokio::test]
async fn cached_alias_keeps_the_required_team_id_timeout() {
    let db = AgentDatabase::start().await;
    let jwks = signing_keys();
    let url = format!("http://{}/jwks", jwks.address);
    let (state, router, id) = exchange_app(&db, url, TeamCase::Standard);
    // Keep the installed identity reader on its live store and isolate the selection lookup.
    let mut live = build(&state).unwrap();
    live.teams = build(&state).unwrap().teams;
    let lookup = Arc::get_mut(&mut live.teams).unwrap();
    lookup.database.as_mut().unwrap().store = Arc::new(AliasTimeout);
    let cached = LiteLLMTeamTableCachedObj {
        team: serde_json::from_str(r#"{"team_id":"team-1","team_alias":"Red"}"#).unwrap(),
        last_refreshed_at: None,
    };
    lookup
        .cache
        .write_team("team_alias:Red", &cached, 60.0)
        .await
        .unwrap();
    assert!(
        lookup
            .cache
            .read_team("team_id:team-1")
            .await
            .unwrap()
            .is_none()
    );
    let team = state.jwt_team_authorization.compose(&state, &live);
    let response = exchange(&router, &id, "Red", "https://public.test:4443").await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let refused: Refused = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(refused.error, "temporarily_unavailable");
    jwks.finish().unwrap();
    drop((team, live, router, state));
    db.close().await;
}

#[tokio::test]
async fn signed_jwt_exchanges_select_the_requested_teams_behind_a_trusted_ingress() {
    let db = AgentDatabase::start().await;
    db.run(r#"INSERT INTO "LiteLLM_TeamTable" (team_id,team_alias,models) VALUES ('red','Red','{}'),('blue','Blue','{}'),('other','Other','{}');
        INSERT INTO "LiteLLM_UserTable" (user_id,user_role,teams) VALUES ('user-1','internal_user','{red,blue}')"#).await;
    let jwks = signing_keys();
    let (state, router, id) = exchange_app(
        &db,
        format!("http://{}/jwks", jwks.address),
        TeamCase::Standard,
    );
    let request = ingress(Request::get(DOCUMENT)).body(Body::empty()).unwrap();
    let metadata = discovery(&router, request).await;
    let available = McpState::shared(&state).oauth.token_exchange_available;
    let contract = native_client_auth_contract(&metadata.issuer, available);
    assert!(
        contract
            .grant_types_supported
            .contains(&TOKEN_EXCHANGE_GRANT_TYPE)
    );
    let advertised = contract.resource;
    assert_eq!(advertised, "https://public.test:4443");
    let first = exchange(&router, &id, "red", &advertised).await;
    assert_eq!(issued_team(first).await, "red");
    let second = exchange(&router, &id, "blue", &advertised).await;
    assert_eq!(issued_team(second).await, "blue");
    let denied = exchange(&router, &id, "other", &advertised).await;
    assert_refusal(denied, "invalid_request").await;
    let wrong = exchange(&router, &id, "red", "http://private.test").await;
    assert_refusal(wrong, "invalid_target").await;
    assert!(super::current().is_none());
    jwks.finish().unwrap();
    drop(router);
    drop(state);
    db.close().await;
}

#[derive(Deserialize)]
struct Refused {
    error: String,
    error_description: String,
}

async fn assert_refusal(response: Response, expected: &str) {
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let body: Refused = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body.error, expected);
}

#[tokio::test]
async fn jwks_outage_is_a_sanitized_temporary_failure() {
    let db = AgentDatabase::start().await;
    let refused = refused_port();
    let (state, router, id) = exchange_app(
        &db,
        format!("http://{}/jwks", refused.address),
        TeamCase::Standard,
    );
    let response = exchange(&router, &id, "red", "https://public.test:4443").await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let body: Refused = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body.error, "temporarily_unavailable");
    assert!(!body.error_description.contains(SUBJECT));
    assert!(!body.error_description.contains("127.0.0.1"));
    drop(router);
    drop(state);
    db.close().await;
}

#[rstest]
#[case::custom_alone(None)]
#[case::conflict(Some("Bearer sk-ignore"))]
#[tokio::test]
async fn introspection_honors_the_custom_header(#[case] alternative: Option<&str>) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from(MASTER));
    config.sections.auth_headers.custom_key_header_name = Some("x-custom-key".to_owned());
    let state = state_for(&config);
    let mut builder = Request::post("/introspect")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("x-custom-key", "Bearer sk-master");
    if let Some(credential) = alternative {
        builder = builder.header(header::AUTHORIZATION, credential);
    }
    let request = builder.body(Body::from("token=opaque")).unwrap();
    let response = app(&state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[derive(Deserialize)]
struct Denial {
    error: Fields,
}

#[derive(Deserialize)]
struct Fields {
    #[serde(rename = "type")]
    kind: String,
    param: Option<String>,
    code: String,
}

#[rstest]
#[case::ordinary(false)]
#[case::conflicting_master(true)]
#[tokio::test]
async fn introspection_keeps_the_no_database_exception(#[case] custom: bool) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from(MASTER));
    let mut builder = Request::post("/introspect")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if custom {
        config.sections.auth_headers.custom_key_header_name = Some("x-custom-key".to_owned());
        builder = builder
            .header(header::AUTHORIZATION, "Bearer sk-master")
            .header("x-custom-key", "Bearer sk-unknown");
    } else {
        builder = builder.header(header::AUTHORIZATION, "Bearer sk-unknown");
    }
    let state = state_for(&config);
    let response = app(&state)
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let body: Denial = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body.error.kind, "no_db_connection");
    assert_eq!(body.error.code, "400");
    assert_eq!(body.error.param, None);
}

#[tokio::test]
async fn team_header_bytes_and_uncached_team_outages_follow_jwt_auth() {
    let db = AgentDatabase::start().await;
    db.run(r#"INSERT INTO "LiteLLM_TeamTable" (team_id,team_alias,models) VALUES
        ('red',chr(195)||chr(169),'{}'),('other',chr(233),'{}');
        INSERT INTO "LiteLLM_UserTable" (user_id,user_role,teams) VALUES ('user-1','internal_user','{red}')"#).await;
    let jwks = signing_keys();
    let (state, router, id) = exchange_app(
        &db,
        format!("http://{}/jwks", jwks.address),
        TeamCase::Standard,
    );
    let resource = "https://public.test:4443";
    // The UTF-8 bytes C3 A9 name two Latin-1 characters in a request header.
    let allowed = exchange(&router, &id, "\u{e9}", resource).await;
    assert_eq!(issued_team(allowed).await, "red");
    let denied = exchange(&router, &id, "other", resource).await;
    assert_refusal(denied, "invalid_request").await;
    db.store().pool.unwrap().close();
    let outage = exchange(&router, &id, "unseen", resource).await;
    assert_eq!(outage.status(), StatusCode::SERVICE_UNAVAILABLE);
    let bytes = to_bytes(outage.into_body(), 8192).await.unwrap();
    let refused: Refused = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(refused.error, "temporarily_unavailable");
    assert!(!refused.error_description.contains("unseen"));
    jwks.finish().unwrap();
    drop(router);
    drop(state);
    db.close().await;
}

#[tokio::test]
async fn skipped_claim_team_outage_does_not_replace_an_unknown_organization_alias() {
    let db = AgentDatabase::start().await;
    db.run(
        r#"INSERT INTO "LiteLLM_UserTable" (user_id,user_role) VALUES ('user-1','internal_user')"#,
    )
    .await;
    let jwks = signing_keys();
    let url = format!("http://{}/jwks", jwks.address);
    let (state, router, id) = exchange_app(&db, url, TeamCase::Fallback);
    let offline = AgentDatabase::start().await;
    let stores = RoutedStores::writer_only(Arc::new(offline.store()));
    let source = state_over(&empty_config(), Some(stores));
    let mut live = build(&state).unwrap();
    live.teams = build(&source).unwrap().teams;
    // Keep organization lookup online while the claim's team database is unavailable.
    let team = state.jwt_team_authorization.compose(&state, &live);
    offline.store().pool.unwrap().close();
    let resource = "https://public.test:4443";
    let skipped = exchange(&router, &id, "", resource).await;
    assert_refusal(skipped, "invalid_request").await;
    let required = exchange(&router, &id, "user-1", resource).await;
    assert_eq!(required.status(), StatusCode::SERVICE_UNAVAILABLE);
    jwks.finish().unwrap();
    drop((team, live, source, router, state));
    offline.close().await;
    db.close().await;
}

struct RejectJwt;

#[async_trait]
impl AuthBackend for RejectJwt {
    async fn jwt(
        &self,
        _token: SecretString,
        request: RequestContext<'_>,
    ) -> Result<AuthenticatedKey, AuthError> {
        assert_eq!(request.route, "/introspect");
        assert!(matches!(request.body.get("client_id"), Some(Json::Text(id)) if id == "browser"));
        Err(AuthError::Failure(Box::new(AuthFailure::Http {
            detail: "JWT rejected".to_owned(),
            status_code: 401,
            param: Some("jwt".to_owned()),
            invalid_virtual_key: false,
        })))
    }
}

enum FailureCase {
    Credential { jwt: bool },
    MalformedBody(ProxyErrorTypes),
}

struct CountFailures {
    calls: AtomicUsize,
    case: FailureCase,
}

#[async_trait]
impl AuthFailureHook for CountFailures {
    async fn transform(&self, call: FailureHookCall<'_>) -> Result<Option<AuthFailure>, HookError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match &self.case {
            FailureCase::Credential { jwt } => {
                if *jwt {
                    assert!(matches!(
                        call.original,
                        AuthFailure::Proxy { exception, .. } if exception.param.as_deref() == Some("jwt")
                    ));
                }
                let hook = Refuse {
                    when: |failure| {
                        let client = failure.request_data.get("client_id");
                        matches!(client, Some(Json::Text(id)) if id == "browser")
                    },
                    param: "credential",
                };
                hook.transform(call).await
            }
            FailureCase::MalformedBody(expected) => {
                assert_eq!(call.error_type, *expected);
                if call.error_type == ProxyErrorTypes::BadRequestError {
                    assert_eq!(source_identity(call.identity).user_id, Some("custom-user"));
                    assert!(call.request_data.is_empty());
                }
                Ok(None)
            }
        }
    }
}

enum Attempt {
    Key,
    Jwt,
    MiddlewareJwt,
}

#[rstest]
#[case::body("/introspect", "token=opaque&client_id=browser", Attempt::Key)]
#[case::query("/introspect?client_id=browser", "token=opaque", Attempt::Key)]
#[case::rejected_jwt("/introspect", "token=opaque&client_id=browser", Attempt::Jwt)]
#[case::jwt_query("/introspect?client_id=browser", "token=opaque", Attempt::Jwt)]
#[case::middleware_form(
    "/introspect",
    "token=opaque&client_id=browser",
    Attempt::MiddlewareJwt
)]
#[case::middleware_query(
    "/introspect?client_id=browser",
    "token=opaque",
    Attempt::MiddlewareJwt
)]
#[tokio::test]
async fn introspection_uses_the_failure_hook_replacement(
    #[case] path: &str,
    #[case] form: &'static str,
    #[case] attempt: Attempt,
) {
    let jwt = !matches!(attempt, Attempt::Key);
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from(MASTER));
    config.sections.auth_backend_dispatch.enable_jwt_auth.0 = jwt;
    let state = state_for(&config);
    let counter = Arc::new(CountFailures {
        calls: AtomicUsize::new(0),
        case: FailureCase::Credential { jwt },
    });
    *state.auth_errors.hook.lock().unwrap() = Some(Arc::<CountFailures>::clone(&counter));
    let mut builder = Request::post(path);
    if jwt {
        let mut ports = state.auth_backend_dispatch.ports();
        ports.backend = Some(Arc::new(RejectJwt));
        state.auth_backend_dispatch.install(ports).unwrap();
        builder = builder.header(header::AUTHORIZATION, "Bearer invalid.jwt.signature");
    }
    let request = builder
        .extension(Arc::clone(&state))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    let mut router = app(&state);
    if matches!(attempt, Attempt::MiddlewareJwt) {
        router = router.layer(from_fn_with_state(Arc::clone(&state), standard_auth));
    }
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(counter.calls.load(Ordering::SeqCst), 1);
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let body: Denial = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body.error.param.as_deref(), Some("credential"));
    assert_eq!(body.error.code, "403");
}

#[rstest]
#[case::body("/introspect", "token=opaque&model_list=foo")]
#[case::query("/introspect?model_list=foo", "token=opaque")]
#[tokio::test]
async fn introspection_checks_the_submitted_form_before_parsing_the_token(
    #[case] path: &str,
    #[case] form: &'static str,
) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from(MASTER));
    config.sections.auth_request_policy.allowed_routes = Some(vec!["/introspect".to_owned()]);
    let state = state_for(&config);
    let request = Request::post(path)
        .extension(RouteScope {
            path: "/edge/introspect".to_owned(),
            root_path: Some("/edge".to_owned()),
            app_root_path: None,
        })
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    let response = app(&state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let body: Denial = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body.error.kind, "auth_error");
    assert_eq!(body.error.param.as_deref(), Some("None"));
    assert_eq!(body.error.code, "401");
}

#[rstest]
#[case::at_limit("/introspect", "token=opaque", StatusCode::OK)]
#[case::with_query("/introspect?client_id=browser", "token=opaque", StatusCode::OK)]
#[case::over_limit("/introspect", "token=opaque!", StatusCode::PAYLOAD_TOO_LARGE)]
#[tokio::test]
async fn introspection_buffers_only_the_allowed_bytes(
    #[case] path: &str,
    #[case] form: &'static str,
    #[case] expected: StatusCode,
) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from(MASTER));
    config.sections.auth_request_policy.max_request_size_mb = Some(0.000_012_f64);
    config.sections.request_size_limit.max_request_size_mb = Some(0.000_012_f64);
    let state = state_for(&config);
    let request = Request::post(path)
        .extension(Arc::clone(&state))
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    let response = app(&state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected);
}

#[tokio::test]
async fn skipped_team_outage_does_not_replace_the_final_membership_denial() {
    let db = AgentDatabase::start().await;
    let jwks = signing_keys();
    let (state, router, id) = exchange_app(
        &db,
        format!("http://{}/jwks", jwks.address),
        TeamCase::Enforce,
    );
    state.jwt_auth.install(&state).await.unwrap();
    let services = state.jwt_provisioning.services().unwrap();
    let user: LiteLLMUserTable = serde_json::from_str(
        r#"{"user_id":"user-1","user_role":"internal_user","teams":["uncached"]}"#,
    )
    .unwrap();
    services.cache.write("user-1", &user, 60.0).await.unwrap();
    drop(services);
    db.store().pool.unwrap().close();
    let resource = "https://public.test:4443";
    let skipped = exchange(&router, &id, "", resource).await;
    assert_refusal(skipped, "invalid_request").await;
    let required = exchange(&router, &id, "required", resource).await;
    assert_eq!(required.status(), StatusCode::SERVICE_UNAVAILABLE);
    jwks.finish().unwrap();
    drop(router);
    drop(state);
    db.close().await;
}

#[rstest]
#[case::body_wins("token=opaque&model_list=foo", StatusCode::FORBIDDEN)]
#[case::query_only("token=opaque", StatusCode::UNAUTHORIZED)]
#[tokio::test]
async fn policy_hook_sees_the_submitted_fields(
    #[case] form: &'static str,
    #[case] expected: StatusCode,
) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from(MASTER));
    let state = state_for(&config);
    *state.auth_errors.hook.lock().unwrap() = Some(Arc::new(Refuse {
        when: |call| matches!(call.request_data.get("model_list"), Some(Json::Text(model)) if model == "foo"),
        param: "credential",
    }));
    let request = Request::post("/introspect?model_list=bar")
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    let response = app(&state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected);
}

#[rstest]
#[case::matched("red", "foo", StatusCode::FORBIDDEN)]
#[case::other_tenant("blue", "foo", StatusCode::UNAUTHORIZED)]
#[case::other_model("red", "bar", StatusCode::UNAUTHORIZED)]
#[tokio::test]
async fn policy_hook_sees_form_metadata_after_client_enrichment(
    #[case] tenant: &str,
    #[case] model: &str,
    #[case] expected: StatusCode,
) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from(MASTER));
    let state = state_for(&config);
    *state.auth_errors.hook.lock().unwrap() = Some(Arc::new(Refuse {
        when: |call| {
            let fields = call.request_data;
            let Some(Json::Object(metadata)) = fields.get("metadata") else {
                return false;
            };
            matches!(metadata.get("tenant"), Some(Json::Text(name)) if name == "red")
                && matches!(fields.get("model_list"), Some(Json::Text(value)) if value == "foo")
        },
        param: "credential",
    }));
    let metadata = format!(r#"{{"tenant":"{tenant}"}}"#);
    let form = Serializer::new(String::new())
        .append_pair("token", "opaque")
        .append_pair("model_list", model)
        .append_pair("metadata", &metadata)
        .finish();
    let request = Request::post("/introspect")
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::USER_AGENT, "integration-test")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    let response = app(&state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected);
}

#[rstest]
#[case::query_only(None, 1, ProxyErrorTypes::BadRequestError)]
#[case::excluded(Some("/token"), 0, ProxyErrorTypes::AuthError)]
#[tokio::test]
async fn introspection_defers_invalid_json_before_merging_query_policy_fields(
    #[case] allowed: Option<&str>,
    #[case] calls: usize,
    #[case] expected: ProxyErrorTypes,
) {
    let mut config = empty_config();
    config.sections.auth_request_policy.allowed_routes =
        allowed.map(|route| vec![route.to_owned()]);
    config.general_settings.master_key = Some(SecretString::from(MASTER));
    let (state, resolved) = counting_state(&config);
    let failures = Arc::new(CountFailures {
        calls: AtomicUsize::new(0),
        case: FailureCase::MalformedBody(expected),
    });
    *state.auth_errors.hook.lock().unwrap() = Some(Arc::<CountFailures>::clone(&failures));
    let request = Request::post("/introspect?model_list=foo")
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("invalid-json"))
        .unwrap();
    let response = app(&state).oneshot(request).await.unwrap();
    assert_eq!(resolved.0.load(Ordering::SeqCst), calls);
    assert_eq!(failures.calls.load(Ordering::SeqCst), 1);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let body: Denial = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body.error.kind, "invalid_request_error");
    assert_eq!(body.error.param.as_deref(), Some("request_body"));
    assert_eq!(body.error.code, "400");
}

struct Counting(AtomicUsize);

fn counting_state(config: &Config) -> (Arc<ServerState>, Arc<Counting>) {
    let mut state = state_for(config);
    let counter = Arc::new(Counting(AtomicUsize::new(0)));
    Arc::get_mut(&mut state).unwrap().virtual_key_auth.custom =
        Some(Arc::<Counting>::clone(&counter));
    (state, counter)
}

#[async_trait]
impl CustomAuth for Counting {
    async fn authenticate(&self, _request: CustomRequest<'_>) -> Result<JsonData, AuthFailure> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(JsonData::Object(BTreeMap::from([(
            "user_id".to_owned(),
            JsonData::String("custom-user".to_owned()),
        )])))
    }
}

async fn standard_auth(
    State(state): State<Arc<ServerState>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let master = state.config.general_settings.master_key.clone();
    Box::pin(authenticate(
        state,
        master,
        request,
        next,
        stage_failure_response,
    ))
    .await
}

#[rstest]
#[case::accepted("/introspect", StatusCode::OK, 1)]
#[case::query_policy("/introspect?model_list=foo", StatusCode::UNAUTHORIZED, 0)]
#[tokio::test]
async fn introspection_reuses_the_middleware_caller(
    #[case] path: &str,
    #[case] expected: StatusCode,
    #[case] calls: usize,
) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from(MASTER));
    let (state, counter) = counting_state(&config);
    let router = app(&state).layer(from_fn_with_state(Arc::clone(&state), standard_auth));
    let request = Request::post(path)
        .extension(Arc::clone(&state))
        .header(header::AUTHORIZATION, "Bearer sk-custom")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("token=opaque"))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected);
    assert_eq!(counter.0.load(Ordering::SeqCst), calls);
}

#[tokio::test]
async fn introspection_needs_a_token_to_reuse_the_caller() {
    let mut config = empty_config();
    let key = SecretString::from(MASTER);
    let context = master_key_context(Some(&key), &key).unwrap().unwrap();
    config.general_settings.master_key = Some(key);
    let state = state_for(&config);
    let request = Request::post("/introspect")
        .extension(context)
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("token=opaque"))
        .unwrap();
    let response = app(&state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}
