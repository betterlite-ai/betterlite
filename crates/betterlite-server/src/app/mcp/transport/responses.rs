use std::slice;
use std::sync::Arc;
use std::vec::IntoIter;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_create::{
    bridge::Created,
    call::ResponsesCreateCall,
    error::{CreateError, InterceptionCause, InterceptionError},
};
use betterlite_core::api::responses_create_http::service::CreateLive;
use betterlite_core::api::responses_mcp_discovery::{
    records::ResponsesMcpDiscoveryInput, service::ResponsesMcpDiscovery,
};
use betterlite_core::api::responses_mcp_events::{
    event::StreamEvent,
    list_tools::{DiscoveredTool, ServerEntry, ToolAttribute, create_mcp_list_tools_events},
};
use betterlite_core::api::responses_mcp_selection::{
    ports::McpServerRegistry as _,
    served::{registry_serves, served_mcp_path_names},
    tools::{LITELLM_PROXY_PREFIX, McpToolConfig, proxy_path_mcp_name},
};
use betterlite_core::api::responses_mcp_tool_selection::should_auto_execute_tools;
use betterlite_core::api::responses_stream_driver::source::{PayloadSource, SourceFailure};
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tools::schemas::{McpTool, mcp_tool_to_responses_api};
use betterlite_openai::api::responses_event_records::event_types::{Extra, OutputItemDoneEvent};
use betterlite_openai::api::responses_shapes::wire::{WireDecodeLimits, decode_responses_shapes};
use percent_encoding::percent_decode_str;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use self::listing::AppListing;
use super::{McpState, Ports, mounted_backend};
use crate::app::mcp::llm_tools::McpLlmTools;
use crate::state::ServerState;

mod listing;

#[derive(Clone)]
pub(crate) struct Caller {
    pub(crate) auth: Arc<UserAPIKeyAuth>,
    pub(crate) address: Option<String>,
}

pub(crate) struct Discovery {
    pub(crate) call: ResponsesCreateCall,
    events: Vec<StreamEvent>,
}

// The UI's approval-required stream only discovers tools. Execution and follow-ups belong to the agentic loop.
pub(crate) async fn discover(
    state: &Arc<ServerState>,
    call: &ResponsesCreateCall,
    caller: Option<&Caller>,
    generate: fn() -> Uuid,
) -> Result<Option<Discovery>, CreateError> {
    let (Some(true), Some([tool]), Some(principal)) = (call.stream, call.tools.as_deref(), caller)
    else {
        return Ok(None);
    };
    let Ok(config) = transcode::<_, McpToolConfig>(tool) else {
        return Ok(None);
    };
    let Some(path) = proxy_path_mcp_name(&config) else {
        return Ok(None);
    };
    if should_auto_execute_tools(&[transcode(tool)?]) {
        return Ok(None);
    }
    let Some(ports) = mounted_backend(&McpState::shared(state).backend) else {
        return Ok(None);
    };
    let mut gateway = McpLlmTools::from_state(state);
    gateway.key = Some(Arc::clone(&principal.auth));
    gateway.snapshot(&ports.mcp).await;
    let policy = &ports.mcp.core.registry.prefixes;
    let Some(name) = registered_name(path, &config, &gateway, policy).await? else {
        return Ok(None);
    };
    let listing = AppListing {
        ports: &ports,
        caller: principal,
        gateway: &gateway,
        names: [name],
    };
    let tools = list(listing, config, call).await?;
    plan(call, transcode(tool)?, &tools, generate()).map(Some)
}

async fn registered_name(
    path: &str,
    config: &McpToolConfig,
    gateway: &McpLlmTools<IgnoredAny>,
    policy: &PrefixPolicy,
) -> Result<Option<String>, CreateError> {
    let decoded = percent_decode_str(path)
        .decode_utf8()
        .map_err(|_error| CreateError::Field {
            field: "tools.server_url",
            expected: "a UTF-8 server name",
        })?;
    if decoded != path && registry_serves(&decoded, &gateway.registered_servers(), policy) {
        return Ok(Some(decoded.into_owned()));
    }
    // Keep literal server names, access groups and database toolsets on the IP-scoped path.
    let served = served_mcp_path_names(slice::from_ref(config), gateway, gateway, policy).await;
    Ok(served.names.into_iter().next())
}

async fn list(
    listing: AppListing<'_>,
    config: McpToolConfig,
    call: &ResponsesCreateCall,
) -> Result<Vec<McpTool>, CreateError> {
    let gateway = listing.gateway;
    let [name] = &listing.names;
    let url = format!("{LITELLM_PROXY_PREFIX}{name}");
    let service = ResponsesMcpDiscovery::new(
        listing,
        gateway.clone(),
        gateway.clone(),
        gateway.settings.clone(),
        ApiLimits::default(),
    );
    let mut input = ResponsesMcpDiscoveryInput {
        request: transcode(&call.kwargs)?,
        tools: vec![config.clone()],
        gateway_tools: vec![McpToolConfig {
            server_url: Some(url),
            ..config
        }],
        permission_context: None,
    };
    // Discovery needs only the presence of a principal. The admitted key stays on the gateway.
    input.request.user_api_key_auth = Some(IgnoredAny);
    let result = Box::pin(service.discover(&input))
        .await
        .map_err(|error| InterceptionError {
            message: error.to_string(),
            source: Some(Box::new(InterceptionCause::Discovery(error))),
        })?;
    Ok(result.tools)
}

fn plan(
    call: &ResponsesCreateCall,
    server: ServerEntry,
    tools: &[McpTool],
    nonce: Uuid,
) -> Result<Discovery, CreateError> {
    let mut listed = Vec::with_capacity(tools.len());
    let mut functions = Vec::with_capacity(tools.len());
    for tool in tools {
        functions.push(transcode(&mcp_tool_to_responses_api(tool))?);
        listed.push(DiscoveredTool {
            name: ToolAttribute::Value(Some(tool.name.clone())),
            description: ToolAttribute::Value(tool.description.clone()),
            input_schema: ToolAttribute::Value(transcode(&tool.input_schema)?),
        });
    }
    let mut request = call.clone();
    request.tools = (!functions.is_empty()).then_some(functions);
    let hex = nonce.simple().to_string();
    let id = format!("mcp_{hex:.8}");
    let listing = create_mcp_list_tools_events(&[server], &id, &listed);
    Ok(Discovery {
        call: request,
        events: listing.events,
    })
}

impl Discovery {
    pub(crate) fn interleave(self, answer: Created<()>) -> Created<()> {
        let Created::Live(live) = answer else {
            return answer;
        };
        let CreateLive { setup, source } = *live;
        let stream = AppStream {
            opened: false,
            last_sequence: 0,
            events: self.events.into_iter(),
            source,
        };
        Created::Live(Box::new(CreateLive {
            setup,
            source: Box::new(stream),
        }))
    }
}

struct AppStream {
    opened: bool,
    last_sequence: i64,
    events: IntoIter<StreamEvent>,
    source: Box<dyn PayloadSource>,
}

#[derive(Deserialize, Serialize)]
struct SequencedEvent {
    r#type: String,
    sequence_number: Option<i64>,
    #[serde(flatten)]
    fields: Extra,
}

#[async_trait]
impl PayloadSource for AppStream {
    async fn next_payload(&mut self) -> Option<Result<Vec<u8>, SourceFailure>> {
        let payload = match self.opened.then(|| self.events.next()).flatten() {
            Some(event) => {
                serde_json::to_vec(&event).map_err(|error| SourceFailure::Decode(error.to_string()))
            }
            None => self.source.next_payload().await?,
        };
        Some(payload.and_then(|body| self.sequence(body)))
    }
}

impl AppStream {
    fn sequence(&mut self, payload: Vec<u8>) -> Result<Vec<u8>, SourceFailure> {
        let limits = ApiLimits::default();
        let wire = WireDecodeLimits {
            max_json_bytes: limits.max_json_bytes,
            max_event_bytes: limits.max_event_bytes,
            max_items: limits.max_items,
        };
        let Ok(mut event) = decode_responses_shapes::<SequencedEvent>(&payload, wire) else {
            return Ok(payload);
        };
        self.opened |= event.r#type == "response.output_item.added";
        let number = match (event.sequence_number, event.r#type.as_str()) {
            (None, "response.output_item.done") => {
                serde_json::from_slice::<OutputItemDoneEvent>(&payload)
                    .ok()
                    .map(|done| done.sequence_number)
            }
            (number, _) => number,
        };
        let Some(incoming) = number else {
            return Ok(payload);
        };
        let sequence = if self.last_sequence > 0 && incoming <= self.last_sequence {
            self.last_sequence.checked_add(1).ok_or_else(|| {
                SourceFailure::Decode("Responses event sequence number overflow".to_owned())
            })?
        } else {
            incoming
        };
        self.last_sequence = self.last_sequence.max(sequence);
        if event.sequence_number == Some(sequence) {
            return Ok(payload);
        }
        event.sequence_number = Some(sequence);
        serde_json::to_vec(&event).map_err(|error| SourceFailure::Decode(error.to_string()))
    }
}

mod tests;
