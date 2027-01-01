use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_core::api::claude_plugin_policy::DB_NOT_CONNECTED;
use betterlite_mcp::registry::public_list::PublicMcpServers as _;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_base::custom_url::CustomUrls;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::PublicGroupStore;
use betterlite_server_ops::public_endpoints::resource_hubs::{
    ResourceHubsState, resource_hubs_routes,
};
use tokio::sync::RwLock;
use tower::ServiceExt as _;

struct NoGroups(Mutex<Option<Vec<String>>>);

impl PublicGroupStore for NoGroups {
    fn groups(&self) -> Option<Vec<String>> {
        self.0.lock().expect("the group store").clone()
    }

    fn set_groups(&self, groups: Vec<String>) {
        *self.0.lock().expect("the group store") = Some(groups);
    }
}

fn state() -> ResourceHubsState {
    ResourceHubsState {
        agents: Arc::new(AgentRegistry::default()),
        public_agent_groups: Arc::new(NoGroups(Mutex::new(None))),
        mcp: Arc::new(RwLock::new(ServerRegistry::new(
            RegistrySettings {
                public_mcp_servers: Vec::new(),
                public_hub_strict: true,
                internal_ip_ranges: None,
            },
            Vec::new(),
            Vec::new(),
        ))),
        plugins: None,
        custom_urls: CustomUrls::default(),
    }
}

fn get(path: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(path)
        .header("host", "testserver")
        .body(Body::empty())
        .expect("the request builds")
}

async fn body_text(application: Router, path: &str) -> (StatusCode, String) {
    let response = application
        .oneshot(get(path))
        .await
        .expect("the route answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("the body reads");
    let text = String::from_utf8(bytes.to_vec()).expect("the body is UTF-8");
    (status, text)
}

#[tokio::test]
async fn agent_hub_empty_when_disabled() {
    let (status, text) = body_text(resource_hubs_routes(state()), "/public/agent_hub").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text, "[]");
}

#[tokio::test]
async fn agent_hub_lists_allowlisted() {
    let agents = AgentRegistry::default();
    let record = r#"{"agent_id":"alpha","agent_name":"alpha","agent_card_params":{"protocolVersion":"0.3.0","name":"planner"}}"#;
    agents.register_agent(serde_json::from_str::<AgentResponse>(record).expect("the agent"));
    let mut hubs = state();
    hubs.agents = Arc::new(agents);
    hubs.public_agent_groups = Arc::new(NoGroups(Mutex::new(Some(vec![String::from("alpha")]))));
    let (status, text) = body_text(resource_hubs_routes(hubs), "/public/agent_hub").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        text.contains(r#""url":"http://testserver/a2a/alpha""#),
        "{text}"
    );
    assert!(text.contains(r#""name":"planner""#), "{text}");
}

#[tokio::test]
async fn mcp_hub_lists_public_server() {
    let record = r#"{"server_id":"open","name":"Open","transport":"http","available_on_public_internet":true}"#;
    let server: MCPServer = serde_json::from_str(record).expect("the MCP server record");
    let mut hubs = state();
    hubs.mcp = Arc::new(RwLock::new(ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        vec![server],
        Vec::new(),
    )));
    let (status, text) = body_text(resource_hubs_routes(hubs), "/public/mcp_hub").await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains(r#""server_id":"open""#), "{text}");
    assert!(text.contains(r#""is_public":true"#), "{text}");
    assert!(text.contains(r#""is_public_explicit":false"#), "{text}");
}

#[tokio::test]
async fn mcp_hub_reads_the_public_list_per_request() {
    let record = r#"{"server_id":"docs","name":"Docs","transport":"http"}"#;
    let server: MCPServer = serde_json::from_str(record).expect("the MCP server record");
    let mut hubs = state();
    hubs.mcp = Arc::new(RwLock::new(ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: true,
            internal_ip_ranges: None,
        },
        vec![server],
        Vec::new(),
    )));
    let registry = Arc::clone(&hubs.mcp);
    let application = resource_hubs_routes(hubs);
    let (_, before) = body_text(application.clone(), "/public/mcp_hub").await;
    assert_eq!(before, "[]");
    registry
        .write()
        .await
        .set_public_mcp_servers(vec![String::from("docs")]);
    let (status, after) = body_text(application, "/public/mcp_hub").await;
    assert_eq!(status, StatusCode::OK);
    assert!(after.contains(r#""server_id":"docs""#), "{after}");
    assert!(after.contains(r#""is_public_explicit":true"#), "{after}");
}

#[tokio::test]
async fn mcp_hub_empty_when_not_public() {
    let (status, text) = body_text(resource_hubs_routes(state()), "/public/mcp_hub").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text, "[]");
}

#[tokio::test]
async fn skill_hub_500_no_database() {
    let (status, text) = body_text(resource_hubs_routes(state()), "/public/skill_hub").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text, format!(r#"{{"detail":"{DB_NOT_CONNECTED}"}}"#));
}
