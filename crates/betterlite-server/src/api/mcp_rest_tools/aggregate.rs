use indexmap::IndexMap;

use betterlite_db::oauth_token_resolution::ports::PrefetchedCredentials;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::registry_ip_filter::IpFilteredIds;
use betterlite_mcp::rest_access::error::{RestAccessError, RestDetail};
use betterlite_mcp::rest_access::user_tokens::{prefetch_user_oauth_creds, v1_oauth2_server_ids};
use betterlite_mcp::server_record::MCPServer;

use crate::mcp::catalog_guard::guard::GuardrailHook;

use super::ToolListState;
use super::error::ToolListError;
use super::facts::CallerFacts;
use super::fetch::{ToolFetchContext, fetch_server_tools};
use super::ports::{FaultTag, ListFault, ServerOutcome, ToolListDeps, ToolListPorts};
use super::reply::ToolListReply;
use super::types::{AggregateBody, ToolResponseObject};

pub async fn list_aggregate<P, H>(
    state: &ToolListState<P, H>,
    filtered: &IpFilteredIds,
    context: &ToolFetchContext<'_>,
) -> Result<ToolListReply, ToolListError>
where
    P: ToolListDeps,
    H: GuardrailHook + Send + Sync,
{
    if filtered.server_ids.is_empty() {
        return Err(ToolListError::Access(empty_access(
            filtered.ip_blocked_count,
            context.facts.client_ip.as_deref(),
        )));
    }
    let prefetched = prefetch_credentials(state, filtered, context.caller).await?;
    let servers: Vec<MCPServer> = {
        let guard = state.registry.read().await;
        filtered
            .server_ids
            .iter()
            .filter_map(|id| guard.server_by_id(id, None).cloned())
            .collect()
    };
    let fetch_context = ToolFetchContext {
        facts: context.facts,
        auth: context.auth,
        caller: context.caller,
        apply_filters: context.apply_filters,
        guardrails: true,
        prefetched: prefetched.as_ref(),
    };
    let (tools, outcomes) = fetch_all(state.ports.as_ref(), &fetch_context, &servers).await;
    Ok(aggregate_reply(state.ports.as_ref(), tools, &outcomes))
}

async fn prefetch_credentials<P, H>(
    state: &ToolListState<P, H>,
    filtered: &IpFilteredIds,
    caller: &CallerFacts,
) -> Result<Option<PrefetchedCredentials>, ToolListError>
where
    P: ToolListDeps,
    H: GuardrailHook + Send + Sync,
{
    // the guard is an awaited temporary, so its deref has to be explicit
    let oauth_ids = v1_oauth2_server_ids(&*state.registry.read().await, &filtered.server_ids)?;
    if oauth_ids.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        prefetch_user_oauth_creds(state.ports.as_ref(), caller.user_id.as_deref()).await,
    ))
}

async fn fetch_all<P>(
    ports: &P,
    context: &ToolFetchContext<'_>,
    servers: &[MCPServer],
) -> (Vec<ToolResponseObject>, IndexMap<String, ServerOutcome>)
where
    P: ToolListDeps,
{
    let mut tools = Vec::new();
    let mut outcomes = IndexMap::new();
    for server in servers {
        match fetch_server_tools(ports, context, server).await {
            Ok(objects) => {
                outcomes.insert(
                    ports.aggregate_server_key(server),
                    ServerOutcome::Ok {
                        tool_count: objects.len(),
                    },
                );
                tools.extend(objects);
            }
            Err(error) => {
                let fault = match &error {
                    ToolListError::Fetch(fetch_error) => ports.classify_list_failure(fetch_error),
                    ToolListError::Access(_)
                    | ToolListError::Filter(_)
                    | ToolListError::AuthDecode(_)
                    | ToolListError::Serde(_)
                    | ToolListError::Pinned(_) => ListFault {
                        tag: FaultTag::Internal,
                        status_code: None,
                    },
                };
                outcomes.insert(
                    ports.aggregate_server_key(server),
                    ServerOutcome::Fault(fault),
                );
            }
        }
    }
    (tools, outcomes)
}

fn aggregate_reply<P>(
    ports: &P,
    tools: Vec<ToolResponseObject>,
    outcomes: &IndexMap<String, ServerOutcome>,
) -> ToolListReply
where
    P: ToolListPorts,
{
    let errors: Vec<String> = outcomes
        .iter()
        .filter_map(|(key, outcome)| match outcome {
            ServerOutcome::Ok { .. } => None,
            ServerOutcome::Fault(fault) => Some(format!("{key}: {}", fault.tag.as_str())),
        })
        .collect();
    let server_outcomes = outcomes
        .iter()
        .map(|(key, outcome)| (key.clone(), ports.outcome_wire_value(outcome)))
        .collect();
    if errors.is_empty() || !tools.is_empty() {
        return ToolListReply::json(
            200,
            &AggregateBody {
                tools,
                error: None,
                message: "Successfully retrieved tools".to_owned(),
                server_outcomes,
            },
        );
    }
    let message = format!("Failed to get tools from servers: {}", errors.join("; "));
    ToolListReply::json(
        200,
        &AggregateBody {
            tools,
            error: Some("partial_failure".to_owned()),
            message,
            server_outcomes,
        },
    )
}

fn empty_access(blocked: usize, client_ip: Option<&str>) -> RestAccessError {
    if blocked > 0 {
        let ip = client_ip.unwrap_or_default();
        return RestAccessError::Http {
            status: 403,
            detail: RestDetail::ErrorMessage {
                error: "ip_filtering".to_owned(),
                message: format!(
                    "No MCP tools are available for your IP address ({ip}). {blocked} server(s) are restricted to internal networks only. To make servers externally accessible, set 'available_on_public_internet: true' in the server configuration."
                ),
            },
        };
    }
    RestAccessError::Http {
        status: 403,
        detail: RestDetail::ErrorMessage {
            error: "access_denied".to_owned(),
            message: "The key is not allowed to access any MCP servers.".to_owned(),
        },
    }
}
