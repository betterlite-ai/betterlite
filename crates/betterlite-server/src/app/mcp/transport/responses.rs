use std::sync::{Arc, PoisonError};
use std::vec::IntoIter;

use async_trait::async_trait;
use axum::{
    extract::{Request, State},
    middleware::Next,
    response::Response,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_create::{
    bridge::Created,
    call::ResponsesCreateCall,
    error::{CreateError, InterceptionError},
};
use betterlite_core::api::responses_create_http::service::CreateLive;
use betterlite_core::api::responses_mcp_events::{
    event::StreamEvent,
    list_tools::{DiscoveredTool, ServerEntry, ToolAttribute, create_mcp_list_tools_events},
};
use betterlite_core::api::responses_mcp_selection::tools::{
    McpToolConfig, deduplicate_mcp_tools, filter_by_allowed_tools, proxy_path_mcp_name,
};
use betterlite_core::api::responses_mcp_tool_selection::should_auto_execute_tools;
use betterlite_core::api::responses_parameters::mcp_headers::extract_mcp_headers;
use betterlite_core::api::responses_stream_driver::source::{PayloadSource, SourceFailure};
use betterlite_mcp::tools::schemas::{McpTool, mcp_tool_to_responses_api};
use betterlite_openai::api::responses_event_records::{
    records::{KnownResponseEvent, ResponsesAPIStreamingResponse},
    wire::decode_responses_event_record,
};
use betterlite_openai::api::responses_shapes::wire::WireDecodeLimits;
use betterlite_server_mcp::mcp::ops_auth::HeaderInput;
use betterlite_server_mcp::mcp::ops_gateway::backend::{GatewayBackend as _, ListingCall};
use betterlite_server_mcp::mcp_path_routes::lookups::McpPathLookups as _;
use percent_encoding::percent_decode_str;
use secrecy::SecretString;
use tokio::task_local;
use uuid::Uuid;

use super::{McpState, Ports, admission::client_ip};
use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;

struct Caller {
    auth: UserAPIKeyAuth,
    address: Option<String>,
}

// Provider receives no request extensions. Keep the key stage's principal out of model kwargs.
task_local! {
    static CALLER: Arc<Caller>;
}

pub(in crate::app::mcp) async fn with_caller(
    State(network): State<Arc<TrustedNetworkSettings>>,
    request: Request,
    next: Next,
) -> Response {
    if !matches!(
        request.uri().path(),
        "/responses" | "/v1/responses" | "/openai/v1/responses"
    ) {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let key = parts
        .extensions
        .get::<AuthContext>()
        .and_then(|context| context.principal.source_key.0.clone());
    let Some(auth) = key else {
        return next.run(Request::from_parts(parts, body)).await;
    };
    let caller = Caller {
        auth,
        address: client_ip(&parts, &network),
    };
    CALLER
        .scope(Arc::new(caller), next.run(Request::from_parts(parts, body)))
        .await
}

pub(crate) struct Discovery {
    pub(crate) call: ResponsesCreateCall,
    events: Vec<StreamEvent>,
}

// The UI's approval-required stream only discovers tools. Execution and follow-ups belong to the agentic loop.
pub(crate) async fn discover(
    state: &Arc<ServerState>,
    call: &ResponsesCreateCall,
    generate: fn() -> Uuid,
) -> Result<Option<Discovery>, CreateError> {
    let (Some(true), Some([tool])) = (call.stream, call.tools.as_deref()) else {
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
    let Ok(caller) = CALLER.try_with(Arc::clone) else {
        return Ok(None);
    };
    let name = percent_decode_str(path)
        .decode_utf8()
        .map_err(|_error| CreateError::Field {
            field: "tools.server_url",
            expected: "a UTF-8 server name",
        })?;
    let Some(ports) = backend(state, &name, &caller).await else {
        return Ok(None);
    };
    let names = [name.into_owned()];
    let tools = list(&ports, &caller, &names, &config, call).await?;
    let separator = &ports.mcp.core.registry.prefixes.separator;
    let filtered = filter_by_allowed_tools(&tools, &[config], separator);
    let (unique, _servers) = deduplicate_mcp_tools(&filtered, &names, separator);
    let server = transcode(tool)?;
    plan(call, server, &unique, generate()).map(Some)
}

async fn backend(state: &Arc<ServerState>, name: &str, caller: &Caller) -> Option<Arc<Ports>> {
    let ports = McpState::shared(state)
        .backend
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .upgrade()?;
    ports
        .server_by_name(name, caller.address.as_deref())
        .await
        .then_some(ports)
}

async fn list(
    ports: &Ports,
    caller: &Caller,
    names: &[String],
    config: &McpToolConfig,
    call: &ResponsesCreateCall,
) -> Result<Vec<McpTool>, CreateError> {
    let header = &ports.state.config.sections.mcp_client_side_auth.header_name;
    let headers = extract_mcp_headers(
        call.kwargs.get("secret_fields"),
        Some(&[transcode(config)?]),
        header,
    )?;
    let raw: Vec<_> = headers
        .raw_headers
        .unwrap_or_default()
        .into_iter()
        .map(|(key, value)| (key, SecretString::from(value)))
        .collect();
    let request = ListingCall {
        names: Some(names),
        headers: HeaderInput {
            auth: Some(&caller.auth),
            raw: &raw,
            per_server: headers.server_auth_headers.as_ref(),
            fallback: headers.auth_header.as_ref(),
            oauth: headers.oauth2_headers.as_ref(),
            scope: None,
        },
        client_ip: caller.address.as_deref(),
        proxy_mode: false,
    };
    let result = ports.list_tools(request, true).await.map_err(|error| {
        tracing::warn!(%error, "MCP app discovery failed");
        InterceptionError {
            message: "MCP app discovery failed".to_owned(),
        }
    })?;
    Ok(transcode(&result.tools)?)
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
    events: IntoIter<StreamEvent>,
    source: Box<dyn PayloadSource>,
}

#[async_trait]
impl PayloadSource for AppStream {
    async fn next_payload(&mut self) -> Option<Result<Vec<u8>, SourceFailure>> {
        if self.opened
            && let Some(event) = self.events.next()
        {
            return Some(
                serde_json::to_vec(&event)
                    .map_err(|error| SourceFailure::Decode(error.to_string())),
            );
        }
        let result = self.source.next_payload().await?;
        // The Responses iterator inserts discovery after the first output item opens.
        if !self.opened
            && let Ok(payload) = &result
        {
            let limits = ApiLimits::default();
            let wire = WireDecodeLimits {
                max_json_bytes: limits.max_json_bytes,
                max_event_bytes: limits.max_event_bytes,
                max_items: limits.max_items,
            };
            if let Ok(ResponsesAPIStreamingResponse::Known(event)) =
                decode_responses_event_record(payload, wire)
            {
                self.opened = matches!(*event, KnownResponseEvent::OutputItemAdded(_));
            }
        }
        Some(result)
    }
}

mod tests;
