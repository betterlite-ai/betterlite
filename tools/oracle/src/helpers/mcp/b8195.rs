use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
// ast-grep-ignore: no-long-names - B10078 owns the existing registry function name
use betterlite_mcp::access_group_servers::config_server_ids_for_access_groups as group_ids;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::mcp::catalog_guard::types::MCPTool;
use betterlite_server::mcp::ops_scoping::denial::denied_access;
use betterlite_server::mcp::ops_scoping::filter_servers;
use betterlite_server::mcp::ops_scoping::resolution::reachable_servers;
use betterlite_server::mcp::ops_scoping::tools::{apply_display_names, filter_tools};
use serde::Deserialize;
use serde_json::json;
use std::future::ready;
use tokio::runtime::Builder;

pub(crate) struct Op;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}
#[derive(Deserialize)]
#[serde(tag = "function", rename_all = "snake_case", deny_unknown_fields)]
enum Call {
    Filter {
        server: Box<MCPServer>,
        tools: Vec<String>,
    },
    Display {
        server: Box<MCPServer>,
        tools: Vec<String>,
    },
    Scope {
        servers: Vec<MCPServer>,
        allowed_ids: Vec<String>,
        requested: Option<Vec<String>>,
        client_ip: Option<String>,
    },
    Denial {
        servers: Vec<MCPServer>,
        allowed_ids: Vec<String>,
        requested: Vec<String>,
        client_ip: Option<String>,
        agent_id: Option<String>,
    },
}
impl Helper for Op {
    type Input = Input;
    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let mut answers = Vec::new();
        for call in &input.calls {
            answers.push(runtime.block_on(answer(call))?);
        }
        Ok(json!({"answers": answers}))
    }
}
async fn answer(call: &Call) -> HelperResult {
    match call {
        Call::Filter { server, tools } => tools_answer(server, tools, true),
        Call::Display { server, tools } => tools_answer(server, tools, false),
        Call::Scope {
            servers,
            allowed_ids,
            requested,
            client_ip,
        } => {
            scope_answer(
                servers,
                allowed_ids,
                requested.as_deref(),
                client_ip.as_deref(),
            )
            .await
        }
        Call::Denial {
            servers,
            allowed_ids,
            requested,
            client_ip,
            agent_id,
        } => {
            denial_answer(
                servers,
                allowed_ids,
                requested,
                client_ip.as_deref(),
                agent_id.as_deref(),
            )
            .await
        }
    }
}
async fn denial_answer(
    servers: &[MCPServer],
    ids: &[String],
    requested: &[String],
    client_ip: Option<&str>,
    agent_id: Option<&str>,
) -> HelperResult {
    let selected = scoped(servers, ids, Some(requested), client_ip).await;
    let records = servers
        .iter()
        .filter(|server| selected.contains(&server.fields.server_id))
        .cloned()
        .collect();
    let denial = denied_access(
        requested,
        agent_id,
        ready(Ok(records)),
        &PrefixPolicy::default(),
    )
    .await;
    Ok(json!({"status": denial.status().as_u16()}))
}

fn tools_answer(server: &MCPServer, tools: &[String], filter: bool) -> HelperResult {
    let mut records: Vec<MCPTool> = tools
        .iter()
        .map(|name| serde_json::from_value(json!({"name": name, "inputSchema": {}})))
        .collect::<Result<_, _>>()
        .or_value_error()?;
    if filter {
        filter_tools(&mut records, server, &PrefixPolicy::default());
    } else {
        apply_display_names(&mut records, server, &PrefixPolicy::default());
    }
    Ok(json!({"tools": records.iter().map(|tool| &tool.name).collect::<Vec<_>>()}))
}
async fn scope_answer(
    servers: &[MCPServer],
    ids: &[String],
    requested: Option<&[String]>,
    client_ip: Option<&str>,
) -> HelperResult {
    let selected = scoped(servers, ids, requested, client_ip).await;
    let allowed: Vec<_> = servers
        .iter()
        .filter(|server| selected.contains(&server.fields.server_id))
        .map(|server| &server.fields.server_id)
        .collect();
    let statuses: Vec<_> = servers
        .iter()
        .map(|server| {
            if selected.contains(&server.fields.server_id) {
                200_u16
            } else {
                403_u16
            }
        })
        .collect();
    Ok(json!({"allowed": allowed, "statuses": statuses}))
}
async fn scoped(
    servers: &[MCPServer],
    ids: &[String],
    requested: Option<&[String]>,
    client_ip: Option<&str>,
) -> Vec<String> {
    let registry = ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        servers.to_vec(),
        Vec::new(),
    );
    let reachable = reachable_servers(&registry, ids, client_ip);
    let selected = filter_servers(requested, reachable, &PrefixPolicy::default(), |group| {
        ready(Ok::<_, std::io::Error>(group_ids(&registry, &[group])))
    })
    .await;
    selected
        .into_iter()
        .map(|server| server.fields.server_id)
        .collect()
}

mod tests;
