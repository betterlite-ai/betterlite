use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_stored_contracts::pinned::parse_pinned_tools;
use betterlite_db::mcp_stored_contracts::{JsonValue, PinnedMCPTool};
use betterlite_mcp::server_record::MCPServer;

use crate::mcp::catalog_guard::description_overrides::apply_description_overrides;
use crate::mcp::catalog_guard::guard::{GuardrailHook, ScanContext};
use crate::mcp::catalog_guard::scan_tool_descriptions;
use crate::mcp::catalog_guard::types::MCPTool;

use super::ToolListState;
use super::enrich::catalog_server;
use super::error::ToolListError;
use super::facts::{CallerFacts, RequestFacts};
use super::fetch::{ToolFetchContext, fetch_raw_tools};
use super::flow::ToolListRequest;
use super::ports::ToolListDeps;

// fetch_pinnable_tool_catalog: the live catalog is fetched with pins and overrides cleared, then scanned
#[must_use]
pub async fn fetch_pinnable_tool_catalog<P, H>(
    state: &ToolListState<P, H>,
    server: &MCPServer,
    request: ToolListRequest<'_>,
    auth: &UserAPIKeyAuth,
) -> Result<BTreeMap<String, PinnedMCPTool>, ToolListError>
where
    P: ToolListDeps,
    H: GuardrailHook + Send + Sync,
{
    let facts = RequestFacts::read(&request, &state.network)?;
    let caller = CallerFacts::read(auth)?;
    let upstream = fetch_live_catalog(state, server, &facts, &caller, auth).await?;
    let scan_server = catalog_server(server);
    let described = apply_description_overrides(&upstream, &scan_server, &state.catalog_prefix);
    let caller_context = caller.context();
    let scan_context = ScanContext {
        server: &scan_server,
        caller: Some(&caller_context),
        headers: &facts.plain_headers,
        identity_header_names: state.scan.identity_header_names.as_slice(),
        custom_key_header_name: state.scan.custom_key_header_name.as_deref(),
        client_side_auth_header_name: state.scan.client_side_auth_header_name.as_str(),
        upstream_credential_names: state.scan.upstream_credential_names.as_slice(),
    };
    let scan = scan_tool_descriptions(&described, &scan_context, state.hook.as_ref()).await;
    pinnable_catalog(&upstream, &scan.served)
}

async fn fetch_live_catalog<P, H>(
    state: &ToolListState<P, H>,
    server: &MCPServer,
    facts: &RequestFacts,
    caller: &CallerFacts,
    auth: &UserAPIKeyAuth,
) -> Result<Vec<MCPTool>, ToolListError>
where
    P: ToolListDeps,
    H: GuardrailHook + Send + Sync,
{
    let mut cleared = server.clone();
    cleared.fields.pinned_tools = None;
    cleared.fields.tool_name_to_description = None;
    let context = ToolFetchContext {
        facts,
        auth,
        caller,
        apply_filters: false,
        guardrails: false,
        prefetched: None,
    };
    fetch_raw_tools(state.ports.as_ref(), &context, &cleared).await
}

pub fn pinnable_catalog(
    upstream: &[MCPTool],
    served: &[MCPTool],
) -> Result<BTreeMap<String, PinnedMCPTool>, ToolListError> {
    let served_names: BTreeSet<&str> = served.iter().map(|tool| tool.name.as_str()).collect();
    let mut entries = BTreeMap::new();
    for tool in upstream {
        if !served_names.contains(tool.name.as_str()) {
            continue;
        }
        // PinnedMCPTool(description=tool.description or "", input_schema=tool.input_schema)
        entries.insert(
            tool.name.clone(),
            JsonValue::Object(BTreeMap::from([
                (
                    "description".to_owned(),
                    JsonValue::String(tool.description.clone().unwrap_or_default()),
                ),
                (
                    "input_schema".to_owned(),
                    JsonValue::Object(tool.input_schema.clone()),
                ),
            ])),
        );
    }
    let parsed = parse_pinned_tools(JsonValue::Object(entries)).map_err(|error| {
        ToolListError::Internal(format!(
            "the pinned tool catalog is not representable: {error}"
        ))
    })?;
    Ok(parsed.unwrap_or_default())
}
