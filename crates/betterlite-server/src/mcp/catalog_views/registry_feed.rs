use std::error::Error as StdError;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry::resolution::ServerAccessCheck;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::{PrefixPolicy, get_server_prefix};
use serde::{Deserialize, Serialize};

use super::refusal::HttpRefusal;
use super::{CatalogError, CatalogRouteError, CatalogViews, request_facts};
use crate::mcp::management_server_access::AccessibleServerSources;

mod tests;

const DEFAULT_VERSION: &str = "1.0.0";
const STREAMABLE_HTTP: &str = "streamable-http";

#[derive(Serialize, Deserialize)]
pub(crate) struct RegistryFeed {
    pub(crate) servers: Vec<RegistryItem>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct RegistryItem {
    pub(crate) server: RegistryEntry,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct RegistryEntry {
    pub(crate) name: String,
    pub(crate) title: String,
    pub(crate) description: String,
    pub(crate) version: String,
    pub(crate) remotes: Vec<RegistryRemote>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct RegistryRemote {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) url: String,
}

fn registry_name(server: &MCPServer) -> &str {
    for candidate in [&server.fields.alias, &server.fields.server_name] {
        if let Some(name) = candidate.as_deref().filter(|text| !text.is_empty()) {
            return name;
        }
    }
    &server.fields.server_id
}

fn registry_remote_url(base_url: &str, path: &str) -> String {
    let normalized_base = base_url.trim_end_matches('/');
    let normalized_path = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    format!("{normalized_base}{normalized_path}")
}

fn server_entry(
    server: &MCPServer,
    base_url: &str,
    policy: &PrefixPolicy,
) -> Option<RegistryEntry> {
    let prefix = get_server_prefix(server, policy);
    if prefix.is_empty() {
        return None;
    }
    let name = registry_name(server);
    let url = registry_remote_url(base_url, &format!("/{prefix}/mcp"));
    Some(RegistryEntry {
        name: name.to_owned(),
        title: name.to_owned(),
        description: name.to_owned(),
        version: DEFAULT_VERSION.to_owned(),
        remotes: vec![RegistryRemote {
            kind: STREAMABLE_HTTP.to_owned(),
            url,
        }],
    })
}

fn builtin_entry(name: &str, description: &str, base_url: &str) -> RegistryEntry {
    let url = registry_remote_url(base_url, "/mcp");
    RegistryEntry {
        name: name.to_owned(),
        title: name.to_owned(),
        description: description.to_owned(),
        version: DEFAULT_VERSION.to_owned(),
        remotes: vec![RegistryRemote {
            kind: STREAMABLE_HTTP.to_owned(),
            url,
        }],
    }
}

pub(crate) async fn mcp_registry<Access, Sources, ToolsFailure, HealthFailure>(
    State(views): State<Arc<CatalogViews<Access, Sources, ToolsFailure, HealthFailure>>>,
    request: Request,
) -> Result<Json<RegistryFeed>, CatalogRouteError<Access, Sources, ToolsFailure>>
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    if !views.enable_mcp_registry {
        return Err(CatalogError::Refusal(HttpRefusal::Text {
            status: StatusCode::NOT_FOUND,
            detail: String::from("MCP registry is not enabled"),
        }));
    }
    let (parts, _body) = request.into_parts();
    let facts = request_facts(&parts, &views.network);
    let mut servers = vec![RegistryItem {
        server: builtin_entry(
            &views.gateway_name,
            &views.gateway_description,
            &facts.base_url,
        ),
    }];
    let registry = views.registry.read().await;
    let mut records = registry.filtered_registry(facts.client_ip.as_deref());
    records.sort_by_cached_key(|(_server_id, server)| registry_name(server).to_owned());
    for (_server_id, server) in records {
        let Some(entry) = server_entry(server, &facts.base_url, &views.prefix_policy) else {
            tracing::debug!(
                "Skipping MCP server {} in registry: MCP server prefix is missing",
                server.fields.server_id
            );
            continue;
        };
        servers.push(RegistryItem { server: entry });
    }
    drop(registry);
    Ok(Json(RegistryFeed { servers }))
}
