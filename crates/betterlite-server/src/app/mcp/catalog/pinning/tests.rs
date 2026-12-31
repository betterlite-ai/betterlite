#![cfg(test)]

use std::collections::BTreeMap;
use std::future::ready;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, Request as HttpRequest};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_mcp::mcp::catalog_guard::guard::{
    GuardrailCallContext, GuardrailFailure, GuardrailHook,
};
use betterlite_server_mcp::mcp::catalog_views::ports::CatalogHealth as _;
use betterlite_server_mcp::mcp::submission_review::{RegistryReload as _, RegistryView as _};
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
use tokio::{net::TcpListener, task::JoinSet};

use super::{fetch, pin_state};
use crate::api::mcp_rest_tools::ToolListState;
use crate::app::mcp::catalog::services;
use crate::app::mcp::state::McpState;
use crate::routes::tests::state_for;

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
            "auth_type":"bearer_token","extra_headers":["X-Docs-Token","Authorization",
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

fn pin_request(specific: Option<&str>, rotated: bool) -> Request {
    let mut request = HttpRequest::post("/v1/mcp/server/docs/pin")
        .header("authorization", "Bearer admission")
        .header("x-proxy-key", "admission")
        .header("x-mcp-auth", "unused")
        .header("x-docs-auth", "shared")
        .header("x-docs-token", "forwarded")
        .header("x-trace", "visible");
    if let Some(value) = specific {
        request = request.header("x-mcp-docs-authorization", value);
    }
    if rotated {
        request = request.header("x-live-token", "new-credential");
    }
    request.body(Body::empty()).unwrap()
}

#[rstest]
#[case::configured(None, "Bearer shared", false)]
#[case::specific(Some("Bearer override"), "Bearer override", false)]
#[case::rotated(None, "Bearer shared", true)]
#[tokio::test]
async fn pin_forwards_credentials_only_to_upstream(
    #[case] specific: Option<&str>,
    #[case] expected: &str,
    #[case] rotated: bool,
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
    let mut row = docs_server(Arc::clone(&seen), &mut tasks).await;
    catalog.add_server(&row).await.unwrap();
    let server = catalog.server_by_id("docs").await.unwrap();
    if rotated {
        row.extra_headers = vec!["X-Live-Token".to_owned()];
        catalog.update(&row).await.unwrap();
    }
    let auth = master_caller().principal.source_key.0.unwrap();
    let active = pin_state(catalog.tools.as_ref().unwrap(), &server, &auth).await;
    let listing = ToolListState {
        ports: active.ports,
        hook: Arc::new(Scan::default()),
        registry: active.registry,
        network: active.network,
        server_prefix: active.server_prefix,
        catalog_prefix: active.catalog_prefix,
        scan: active.scan,
    };
    let (parts, _body) = pin_request(specific, rotated).into_parts();
    let result = fetch(&listing, &server, &parts, &auth).await.unwrap();
    tasks.shutdown().await;
    assert!(result.contains_key("lookup"));
    check_headers(&seen, &listing.hook, expected);
}

fn check_headers(seen: &Upstream, hook: &Scan, expected: &str) {
    let requests = seen.lock().unwrap();
    let headers = requests.last().unwrap();
    assert_eq!(headers["authorization"], expected);
    assert_eq!(headers["x-docs-token"], "forwarded");
    assert!(!headers.contains_key("x-live-token"));
    assert!(!headers.contains_key("x-proxy-key"));
    assert!(!headers.contains_key("x-mcp-auth"));
    assert!(!headers.contains_key("x-docs-auth"));
    drop(requests);
    let metadata = hook.0.lock().unwrap().take().unwrap();
    assert_eq!(
        metadata,
        BTreeMap::from([("x-trace".to_owned(), "visible".to_owned())])
    );
}
