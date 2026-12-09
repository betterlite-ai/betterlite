use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
// ast-grep-ignore: no-long-names - B10078 owns the existing registry function name
use betterlite_mcp::access_group_servers::config_server_ids_for_access_groups as group_ids;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_mcp::mcp::catalog_guard::types::MCPTool;
use betterlite_server_mcp::mcp::ops_scoping::denial::denied_access;
use betterlite_server_mcp::mcp::ops_scoping::filter_servers;
use betterlite_server_mcp::mcp::ops_scoping::resolution::reachable_servers;
use betterlite_server_mcp::mcp::ops_scoping::tools::{apply_display_names, filter_tools};
use serde::{Deserialize, Serialize};
use serde_json::json;
use server::Server;
use std::future::ready;
use std::io::Error;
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
        server: Box<Server>,
        tools: Vec<String>,
    },
    Display {
        server: Box<Server>,
        tools: Vec<String>,
    },
    Scope(ScopeInput),
    Denial {
        #[serde(flatten)]
        scope: ScopeInput,
        agent_id: Option<String>,
    },
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScopeInput {
    servers: Vec<Server>,
    allowed_ids: Vec<String>,
    requested: Option<Vec<String>>,
    client_ip: Option<String>,
}
#[derive(Serialize)]
struct ScopeAnswer<'servers> {
    allowed: Vec<&'servers str>,
    statuses: Vec<u16>,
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
        Call::Filter { server, tools } => tools_answer(&server.record, tools, true),
        Call::Display { server, tools } => tools_answer(&server.record, tools, false),
        Call::Scope(scope) => {
            let records = scoped(scope).await;
            serde_json::to_value(scope_answer(&scope.servers, &records)).or_value_error()
        }
        Call::Denial { scope, agent_id } => {
            let records = scoped(scope).await;
            let denial = denied_access(
                scope.requested.as_deref().unwrap_or_default(),
                agent_id.as_deref(),
                ready(Ok(records)),
                &PrefixPolicy::default(),
            )
            .await;
            Ok(json!({"status": denial.status().as_u16()}))
        }
    }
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
fn scope_answer<'servers>(
    servers: &'servers [Server],
    selected: &[MCPServer],
) -> ScopeAnswer<'servers> {
    let mut allowed = Vec::new();
    let mut statuses = Vec::new();
    for server in servers {
        if selected
            .iter()
            .any(|record| record.fields.server_id == server.record.fields.server_id)
        {
            allowed.push(server.record.fields.server_id.as_str());
            statuses.push(200_u16);
        } else {
            statuses.push(403_u16);
        }
    }
    ScopeAnswer { allowed, statuses }
}
async fn scoped(input: &ScopeInput) -> Vec<MCPServer> {
    let registry = ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        input
            .servers
            .iter()
            .map(|server| server.record.clone())
            .collect(),
        Vec::new(),
    );
    let reachable = reachable_servers(&registry, &input.allowed_ids, input.client_ip.as_deref());
    filter_servers(
        input.requested.as_deref(),
        reachable,
        &PrefixPolicy::default(),
        |group| ready(Ok::<_, Error>(group_ids(&registry, &[group]))),
    )
    .await
}

mod server;
mod tests;
