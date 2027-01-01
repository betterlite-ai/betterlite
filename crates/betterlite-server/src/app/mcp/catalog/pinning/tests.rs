#![cfg(test)]

use std::collections::BTreeMap;
use std::future::ready;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::request::{Builder, Parts};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request as HttpRequest};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use axum::routing::post;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp_stored_contracts::{JsonValue, MCPAuth};
use betterlite_guardrails::mcp_jwt_signer::JwtSigner;
use betterlite_guardrails::mcp_jwt_signer::signer_settings::SignerOptions;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use betterlite_server_base::credential_headers::REDACTED_VALUE;
use betterlite_server_mcp::mcp::catalog_guard::guard::{
    GuardrailCallContext, GuardrailFailure, GuardrailHook,
};
use betterlite_server_mcp::mcp::catalog_views::ports::CatalogHealth as _;
use betterlite_server_mcp::mcp::submission_review::{
    CatalogFetchError, CatalogFetcher as _, RegistryReload as _, RegistryView as _,
};
use rmcp::{
    RoleServer, ServerHandler,
    model::{
        ErrorData, JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion,
        ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::{net::TcpListener, task::JoinSet};

use super::{credentials, fetch, pin_state};
use crate::api::mcp_rest_tools::ports::{ServerToolsRequest, ToolListPorts as _};
use crate::api::mcp_rest_tools::{ScanSettings, ToolListState};
use crate::app::mcp::catalog::{Catalog, services};
use crate::app::mcp::state::McpState;
use crate::app::tests::master_key_config;
use crate::auth::failures::stage_failure_response;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use crate::virtual_key_auth::authorize;

struct Docs;

impl ServerHandler for Docs {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send {
        ready(Ok(ListToolsResult::with_all_items(vec![Tool::new(
            "lookup",
            "Find documents",
            JsonObject::new(),
        )])))
    }
}

type Upstream = Arc<Mutex<Vec<HeaderMap>>>;

async fn record(State(seen): State<Upstream>, request: Request, next: Next) -> Response {
    if request.method() == Method::POST {
        seen.lock().unwrap().push(request.headers().clone());
    }
    next.run(request).await
}

async fn docs_server(seen: Upstream, tasks: &mut JoinSet<()>) -> McpServerTable {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let service: StreamableHttpService<Docs, LocalSessionManager> = StreamableHttpService::new(
        || Ok(Docs),
        Arc::default(),
        StreamableHttpServerConfig::default(),
    );
    let app = Router::new()
        .nest_service("/mcp", service)
        .layer(from_fn_with_state(seen, record));
    tasks.spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let mut row: McpServerTable = serde_json::from_str(
        r#"{"server_id":"docs","server_name":"docs","transport":"http",
            "auth_type":"bearer_token","credentials":{"auth_value":"configured"},
            "extra_headers":["X-Docs-Token","Authorization",
            "X-Proxy-Key","X-Mcp-Auth","X-Docs-Auth"]}"#,
    )
    .unwrap();
    row.url = Some(format!("http://{address}/mcp"));
    row
}

#[derive(Default)]
struct Scan(Mutex<Option<BTreeMap<String, String>>>);

impl GuardrailHook for Scan {
    async fn pre_call_hook(
        &self,
        context: GuardrailCallContext<'_>,
    ) -> Result<Option<BTreeMap<String, JsonValue>>, GuardrailFailure> {
        *self.0.lock().unwrap() = Some(context.headers.clone());
        Ok(None)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Configured,
    Specific,
    Repeated,
    Collision,
    MixedCase,
    Rotated,
    Stored,
    Static,
    NoExtras,
    Redacted,
}

fn pin_request(scenario: Scenario) -> Request {
    let mut request = HttpRequest::post("/v1/mcp/server/docs/pin")
        .header("x-proxy-key", "admission")
        .header("x-mcp-auth", "unused")
        .header("x-trace", "visible");
    if scenario != Scenario::Redacted {
        request = request.header("authorization", "Bearer admission");
    }
    if !matches!(scenario, Scenario::NoExtras | Scenario::Redacted) {
        request = request.header("x-docs-token", "forwarded");
    }
    if scenario != Scenario::Stored {
        request = request.header("x-docs-auth", "shared");
    }
    let prepared = match scenario {
        Scenario::Configured | Scenario::Stored | Scenario::Static => request,
        Scenario::Repeated => request.header("X-Docs-Auth", "second"),
        Scenario::Specific => request
            .header("x-mcp-docs-authorization", "Bearer first")
            .header("X-MCP-Docs-Authorization", "Bearer override"),
        Scenario::Collision | Scenario::MixedCase => request
            .header("x-mcp-docs-authorization", "Bearer override")
            .header("x-mcp-docs-x-docs-token", "specific"),
        Scenario::Rotated => request.header("x-live-token", "new-credential"),
        Scenario::NoExtras => request.header("x-api-key", "other-key"),
        Scenario::Redacted => request
            .header("authorization", "Bearer sk-ant-oat-example")
            .header("cookie", "session=private")
            .header("proxy-authorization", "Basic private"),
    };
    prepared.body(Body::empty()).unwrap()
}

async fn register_docs(
    catalog: &Catalog,
    mut row: McpServerTable,
    scenario: Scenario,
) -> MCPServer {
    if matches!(scenario, Scenario::NoExtras | Scenario::Redacted) {
        row.extra_headers.clear();
    }
    if matches!(scenario, Scenario::Collision | Scenario::Static) {
        row.extra_headers = vec!["x-docs-token".to_owned()];
    }
    if scenario == Scenario::Static {
        row.static_headers =
            Some(serde_json::from_str(r#"{"X-Docs-Token":"configured-static"}"#).unwrap());
    }
    if matches!(scenario, Scenario::Stored | Scenario::Repeated) {
        row.is_byok.0 = true;
        catalog
            .mcp
            .core
            .registry
            .byok_credentials
            .cache_byok_credential("reviewer", "docs", Some(SecretString::from("cached")));
    }
    catalog.add_server(&row).await.unwrap();
    let server = catalog.server_by_id("docs").await.unwrap();
    if scenario == Scenario::Rotated {
        row.extra_headers = vec!["X-Live-Token".to_owned()];
        catalog.update(&row).await.unwrap();
    }
    server
}

#[rstest]
#[case::configured(Scenario::Configured, "Bearer shared", None)]
#[case::specific(Scenario::Specific, "Bearer override", None)]
#[case::repeated(Scenario::Repeated, "Bearer shared", None)]
#[case::collision(Scenario::Collision, "Bearer override", Some("specific"))]
#[case::mixed_case(Scenario::MixedCase, "Bearer override", Some("specific"))]
#[case::rotated(Scenario::Rotated, "Bearer shared", None)]
#[case::configured_over_cached_byok(Scenario::Stored, "Bearer configured", None)]
#[case::static_over_caller(Scenario::Static, "Bearer shared", Some("configured-static"))]
#[case::no_extra_headers(Scenario::NoExtras, "Bearer shared", None)]
#[case::redacted_placeholders(Scenario::Redacted, "Bearer shared", None)]
#[tokio::test]
async fn pin_forwards_credentials_only_to_upstream(
    #[case] scenario: Scenario,
    #[case] authorization: &str,
    #[case] token: Option<&str>,
) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {mcp_client_side_auth_header_name: X-Docs-Auth, litellm_key_header_name: X-Proxy-Key}")
    .unwrap();
    let state = state_for(&config);
    let catalog = services(&state, &McpState::shared(&state));
    let seen = Upstream::default();
    let mut tasks = JoinSet::new();
    let row = docs_server(Arc::clone(&seen), &mut tasks).await;
    let server = register_docs(&catalog, row, scenario).await;
    let caller = caller_through_key_stage(r#"{"user_id":"reviewer"}"#);
    let auth = caller.principal.source_key.0.unwrap();
    let (parts, _body) = pin_request(scenario).into_parts();
    let active = pin_state(&catalog, &server, &auth, &parts.headers)
        .await
        .unwrap();
    let listing = ToolListState {
        ports: active.ports,
        hook: Arc::new(Scan::default()),
        registry: active.registry,
        network: active.network,
        server_prefix: active.server_prefix,
        catalog_prefix: active.catalog_prefix,
        scan: active.scan,
    };
    let result = fetch(&listing, &server, &parts, &auth).await.unwrap();
    tasks.shutdown().await;
    assert!(result.contains_key("lookup"));
    check_headers(&seen, authorization, token);
    check_metadata(&listing.hook, scenario);
}

fn check_headers(seen: &Upstream, authorization: &str, token: Option<&str>) {
    let requests = seen.lock().unwrap();
    let headers = requests.last().unwrap();
    assert_eq!(headers["authorization"], authorization);
    assert_eq!(
        headers
            .get("x-docs-token")
            .map(|value| value.to_str().unwrap()),
        token
    );
    assert_eq!(
        headers.get_all("x-docs-token").iter().count(),
        usize::from(token.is_some())
    );
    assert!(!headers.contains_key("x-mcp-docs-x-docs-token"));
    assert!(!headers.contains_key("x-live-token"));
    assert!(!headers.contains_key("x-proxy-key"));
    assert!(!headers.contains_key("x-mcp-auth"));
    assert!(!headers.contains_key("x-docs-auth"));
    assert!(!headers.contains_key("x-api-key"));
    assert!(!headers.contains_key("cookie"));
    assert!(!headers.contains_key("proxy-authorization"));
}

fn check_metadata(hook: &Scan, scenario: Scenario) {
    let metadata = hook.0.lock().unwrap().take().unwrap();
    let mut expected = BTreeMap::from([("x-trace".to_owned(), "visible".to_owned())]);
    if scenario == Scenario::Redacted {
        expected.insert("authorization".to_owned(), REDACTED_VALUE.to_owned());
        expected.insert("cookie".to_owned(), REDACTED_VALUE.to_owned());
        expected.insert("proxy-authorization".to_owned(), REDACTED_VALUE.to_owned());
    }
    assert_eq!(metadata, expected);
}

#[rstest]
#[case::admission(None, "Bearer sk-master", "Bearer configured")]
#[case::separate(Some("x-litellm-api-key"), "Bearer upstream", "Bearer upstream")]
#[case::repeated_key(Some("x-litellm-api-key"), "bearer sk-master", "Bearer configured")]
#[case::normalized_key(Some("x-litellm-api-key"), "BEARER  sk-master", "Bearer configured")]
#[case::bare_key(Some("x-litellm-api-key"), "sk-master", "Bearer configured")]
#[case::custom(Some("x-proxy-key"), "Bearer upstream", "Bearer upstream")]
#[case::server_header(Some("x-mcp-docs-authorization"), "Bearer upstream", "Bearer upstream")]
#[tokio::test]
async fn pin_separates_authorization(
    #[case] proxy_header: Option<&str>,
    #[case] authorization: &str,
    #[case] expected: &str,
) {
    let (config, request) = pin_input("Authorization", proxy_header, authorization);
    let state = state_for(&config);
    let catalog = services(&state, &McpState::shared(&state));
    let seen = Upstream::default();
    let mut tasks = JoinSet::new();
    let row = docs_server(Arc::clone(&seen), &mut tasks).await;
    let server = register_docs(&catalog, row, Scenario::Configured).await;
    let parts = admit_pin(state, config.general_settings.master_key, request).await;
    let caller = parts.extensions.get::<AuthContext>().unwrap();
    let auth = caller.principal.source_key.0.as_ref().unwrap();
    let tools = catalog.fetch_pinnable(&server, &parts, auth).await.unwrap();
    tasks.shutdown().await;
    assert!(tools.contains_key("lookup"));
    check_authorization(&seen, expected);
}

fn pin_input(shared: &str, proxy: Option<&str>, authorization: &str) -> (Config, Builder) {
    let mut config = master_key_config();
    config.sections.mcp_client_side_auth.header_name = shared.to_owned();
    let mut request =
        HttpRequest::post("/v1/mcp/server/docs/pin").header("authorization", authorization);
    if let Some(name) = proxy {
        request = request.header(name, "Bearer sk-master");
        if name != "x-litellm-api-key" {
            config.sections.auth_headers.custom_key_header_name = Some(name.to_owned());
        }
    }
    (config, request)
}

async fn admit_pin(
    state: Arc<ServerState>,
    master: Option<SecretString>,
    request: Builder,
) -> Parts {
    let incoming = request
        .extension(Arc::clone(&state))
        .body(Body::empty())
        .unwrap();
    let Ok(admitted) = Box::pin(authorize(state, master, incoming, stage_failure_response)).await
    else {
        panic!("proxy admission failed");
    };
    admitted.into_parts().0
}

fn check_authorization(seen: &Upstream, expected: &str) {
    let requests = seen.lock().unwrap();
    assert!(!requests.is_empty());
    assert!(requests.iter().all(|headers| {
        assert!(!headers.contains_key("x-litellm-mcp-debug"));
        headers
            .get_all("authorization")
            .iter()
            .map(|value| value.to_str().unwrap())
            .eq([expected])
    }));
}

async fn install_signer(state: &ServerState, tasks: &mut JoinSet<()>) -> Upstream {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Upstream::default();
    let app = Router::new()
        .route("/introspect", post(|| async { r#"{"active":false}"# }))
        .layer(from_fn_with_state(Arc::clone(&seen), record));
    tasks.spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let options = SignerOptions {
        access_token_discovery_uri: Some(format!("http://{address}/discovery")),
        token_introspection_endpoint: Some(format!("http://{address}/introspect")),
        debug_headers: true,
        issuer: None,
        audience: None,
        ttl_seconds: None,
        verify_issuer: None,
        verify_audience: None,
        end_user_claim_sources: None,
        add_claims: None,
        set_claims: None,
        remove_claims: None,
        channel_token_audience: None,
        channel_token_ttl: None,
        required_claims: None,
        optional_claims: None,
        allowed_scopes: None,
        timeout: None,
    };
    let environment = BTreeMap::<String, String>::new();
    let signer = JwtSigner::new(&options, &environment, state.shared.http.client.clone()).unwrap();
    state.shared.jwt_signer.set(Arc::new(signer));
    seen
}

#[rstest]
#[case::shared("Authorization", None, "Bearer sk-master", Some("Bearer configured"))]
#[case::server(
    "X-MCP-Auth",
    Some("x-mcp-docs-authorization"),
    "Bearer upstream",
    Some("Bearer configured")
)]
#[case::separate(
    "Authorization",
    Some("x-litellm-api-key"),
    "Bearer upstream",
    Some("Bearer upstream")
)]
#[case::absent("X-MCP-Auth", Some("x-litellm-api-key"), "Bearer upstream", None)]
#[tokio::test]
async fn pin_signs_only_without_an_override(
    #[case] shared: &str,
    #[case] proxy: Option<&str>,
    #[case] authorization: &str,
    #[case] expected: Option<&str>,
) {
    let (config, request) = pin_input(shared, proxy, authorization);
    let state = state_for(&config);
    let mut tasks = JoinSet::new();
    let introspections = install_signer(&state, &mut tasks).await;
    let catalog = services(&state, &McpState::shared(&state));
    let seen = Upstream::default();
    let row = docs_server(Arc::clone(&seen), &mut tasks).await;
    let server = register_docs(&catalog, row, Scenario::Configured).await;
    let parts = admit_pin(state, config.general_settings.master_key, request).await;
    let caller = parts.extensions.get::<AuthContext>().unwrap();
    let auth = caller.principal.source_key.0.as_ref().unwrap();
    let result = catalog.fetch_pinnable(&server, &parts, auth).await;
    tasks.shutdown().await;
    if let Some(token) = expected {
        assert!(introspections.lock().unwrap().is_empty());
        assert!(result.unwrap().contains_key("lookup"));
        check_authorization(&seen, token);
    } else {
        assert_eq!(introspections.lock().unwrap().len(), 1);
        assert!(matches!(result, Err(CatalogFetchError::Failed { .. })));
        assert!(seen.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn pin_listing_uses_stored_oauth_extras_from_the_rest_port() {
    let state = state_for(&master_key_config());
    let catalog = services(&state, &McpState::shared(&state));
    let seen = Upstream::default();
    let mut tasks = JoinSet::new();
    let mut row = docs_server(Arc::clone(&seen), &mut tasks).await;
    row.credentials = None;
    let server = register_docs(&catalog, row, Scenario::Configured).await;
    let caller = caller_through_key_stage(r#"{"user_id":"reviewer"}"#);
    let auth = caller.principal.source_key.0.unwrap();
    let incoming = HttpRequest::post("/")
        .header("authorization", "Bearer admission")
        .header("x-docs-token", "caller")
        .body(Body::empty())
        .unwrap();
    let active = pin_state(&catalog, &server, &auth, incoming.headers())
        .await
        .unwrap();
    let request = ServerToolsRequest {
        root: None,
        server: &server,
        server_auth_header: None,
        extra_headers: Some(BTreeMap::from([(
            "Authorization".to_owned(),
            "Bearer oauth".to_owned(),
        )])),
        raw_headers: &BTreeMap::new(),
        client_ip: None,
        user_auth: Some(&auth),
        guardrails: false,
    };
    let tools = active.ports.list_server_tools(request).await.unwrap();
    tasks.shutdown().await;
    assert_eq!(tools.first().unwrap().name, "lookup");
    check_headers(&seen, "Bearer oauth", None);
}

#[rstest]
#[case::configured(Some("sk-master"), false)]
#[case::unrelated(Some("other"), true)]
#[case::unset(None, true)]
fn pin_keeps_master_key_out_of_raw_headers(#[case] master: Option<&str>, #[case] retained: bool) {
    let request = HttpRequest::post("/")
        .header("authorization", "Bearer sk-master")
        .header("x-mcp-docs-key", "sk-master")
        .header("x-trace", "visible")
        .body(Body::empty())
        .unwrap();
    let key = master.map(SecretString::from);
    let raw = credentials::raw(request.headers(), key.as_ref());
    let fields = raw.into_iter().collect::<BTreeMap<_, _>>();
    assert_eq!(fields.contains_key("authorization"), retained);
    assert_eq!(fields.contains_key("x-mcp-docs-key"), retained);
    assert_eq!(fields["x-trace"].expose_secret(), "visible");
}

#[rstest]
#[case::forwarded_token("x-docs-token", false)]
#[case::shared_auth("x-docs-auth", false)]
#[case::proxy_key("x-proxy-key", false)]
#[case::server_key("x-mcp-docs-key", false)]
#[case::trace("x-trace", true)]
#[case::identity("x-user", true)]
#[case::client_ip("x-forwarded-for", true)]
#[case::host("host", true)]
#[case::forwarded_host("x-forwarded-host", true)]
#[case::forwarded_proto("x-forwarded-proto", true)]
#[case::forwarded_port("x-forwarded-port", true)]
fn pin_metadata_preserves_identity_and_network_inputs(#[case] field: &str, #[case] retained: bool) {
    let scan = ScanSettings {
        identity_header_names: vec!["X-User".to_owned()],
        custom_key_header_name: Some("X-Proxy-Key".to_owned()),
        client_side_auth_header_name: "X-Docs-Auth".to_owned(),
        upstream_credential_names: Vec::from(
            [
                "X-Docs-Token",
                "X-User",
                "X-Forwarded-For",
                "Host",
                "X-Forwarded-Host",
                "X-Forwarded-Proto",
                "X-Forwarded-Port",
            ]
            .map(str::to_owned),
        ),
    };
    let name = HeaderName::from_bytes(field.as_bytes()).unwrap();
    let value = HeaderValue::from_static("trace");
    let observed = credentials::metadata(&name, &value, &scan);
    assert_eq!(observed, retained.then_some(value.as_bytes()), "{field}");
}

#[rstest]
#[case::bearer("Authorization")]
#[case::api_key("api-key")]
#[case::x_api_key("x-api-key")]
#[case::google("x-goog-api-key")]
#[case::subscription("ocp-apim-subscription-key")]
#[case::litellm("x-litellm-api-key")]
fn pin_omits_standard_credentials_before_rest_even_without_extras(#[case] field: &str) {
    let name = HeaderName::from_bytes(field.as_bytes()).unwrap();
    let value = HeaderValue::from_static("Bearer admission");
    let scan = ScanSettings::default();
    assert!(scan.upstream_credential_names.is_empty());
    assert_eq!(credentials::metadata(&name, &value, &scan), None);
}

#[rstest]
#[case::cookie("cookie")]
#[case::proxy("proxy-authorization")]
fn pin_redacts_before_rest_copies_metadata(#[case] field: &str) {
    let name = HeaderName::from_bytes(field.as_bytes()).unwrap();
    let value = HeaderValue::from_static("private");
    let scan = ScanSettings::default();
    assert_eq!(
        credentials::metadata(&name, &value, &scan),
        Some(REDACTED_VALUE.as_bytes())
    );
}

#[rstest]
#[case::bare("sk-ant-oat-example")]
#[case::bearer("Bearer sk-ant-oat-example")]
fn pin_keeps_only_the_oauth_type_for_the_guardrail_sanitizer(#[case] input: &str) {
    let name = HeaderName::from_static("authorization");
    let value = HeaderValue::from_bytes(input.as_bytes()).unwrap();
    let mut scan = ScanSettings::default();
    assert_eq!(
        credentials::metadata(&name, &value, &scan),
        Some(b"sk-ant-oat".as_slice())
    );
    scan.client_side_auth_header_name = "Authorization".to_owned();
    assert_eq!(credentials::metadata(&name, &value, &scan), None);
}

#[test]
fn pin_decodes_server_credentials_as_latin1_and_canonicalizes_authorization() {
    let server = serde_json::from_str(
        r#"{"server_id":"docs","name":"docs","server_name":"docs","transport":"http"}"#,
    )
    .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-mcp-docs-authorization",
        HeaderValue::from_bytes(b"Bearer token-\xe9").unwrap(),
    );
    let selected = credentials::resolve(&headers, &server, &ScanSettings::default()).unwrap();
    let Some(AuthValue::Headers(fields)) = selected else {
        panic!("missing server credentials");
    };
    assert_eq!(
        fields["Authorization"].expose_secret(),
        "Bearer token-\u{e9}"
    );
}

#[test]
fn pin_auth_ignores_routing_headers_and_unprefixed_extras() {
    let server = serde_json::from_str(
        r#"{"server_id":"access","name":"access","server_name":"access","transport":"http",
            "extra_headers":["Cookie","X-MCP-Key","X-Docs-Token","X-Trace"]}"#,
    )
    .unwrap();
    let request = HttpRequest::post("/")
        .header("x-mcp-access-groups", "docs")
        .header("x-mcp-servers", "access")
        .header("x-mcp-key", "unknown")
        .header("x-mcp-other-authorization", "other")
        .header("x-docs-token", "caller")
        .body(Body::empty())
        .unwrap();
    let selected =
        credentials::resolve(request.headers(), &server, &ScanSettings::default()).unwrap();
    assert!(selected.is_none());
}

#[rstest]
#[case::oauth(MCPAuth::Oauth2)]
#[case::bearer(MCPAuth::BearerToken)]
#[tokio::test]
async fn pin_never_substitutes_cached_byok(#[case] auth_type: MCPAuth) {
    let state = state_for(&master_key_config());
    let catalog = services(&state, &McpState::shared(&state));
    let mut server: MCPServer = serde_json::from_str(
        r#"{"server_id":"docs","name":"docs","transport":"http","is_byok":true}"#,
    )
    .unwrap();
    server.fields.auth_type = Some(auth_type);
    state
        .shared
        .mcp_registry
        .byok_credentials
        .cache_byok_credential("reviewer", "docs", Some(SecretString::from("cached")));
    let caller = caller_through_key_stage(r#"{"user_id":"reviewer"}"#);
    let key = caller.principal.source_key.0.unwrap();
    let headers = HeaderMap::new();
    let active = pin_state(&catalog, &server, &key, &headers).await.unwrap();
    assert!(active.ports.auth.is_none());
}
