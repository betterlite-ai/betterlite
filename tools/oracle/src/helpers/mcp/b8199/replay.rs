use async_trait::async_trait;
use betterlite_core::api::mcp_client_resources::types::{
    GetPromptRequestParams, GetPromptResult, Prompt, PromptMessage, PromptRole, ReadResourceResult,
    Resource, ResourceContents, ResourceTemplate,
};
use betterlite_mcp::client::tools::result::{
    CallToolResult, ContentBlock, TextContent, ToolCallResult,
};
use betterlite_mcp::faults::list_outcomes::{
    AggregateToolListing, ListFaultCategory, ServerListFault, ServerListOk, ServerOutcome,
};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::names::add_server_prefix_to_name;
use betterlite_mcp::server_utils::prefixes::{PrefixPolicy, get_server_prefix};
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use betterlite_prompts::arguments::json::Object;
use betterlite_server_mcp::mcp::catalog_guard::types::MCPTool;
use betterlite_server_mcp::mcp::ops_execution::types::RequestData;
use betterlite_server_mcp::mcp::ops_execution::virtual_dispatch::VirtualCall;
use betterlite_server_mcp::mcp::ops_gateway::backend::{
    DetailCall, EnrichCall, ExecuteCall, GatewayBackend, ListingCall, ScopedCall, ToolCall,
};
use betterlite_server_mcp::mcp::ops_gateway::error::GatewayError;
use betterlite_server_mcp::mcp::ops_gateway::operation::ProgressSink;
use betterlite_server_mcp::mcp::ops_listing::backend::{DiscoveryItems, DiscoveryKind};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;
use url::Url;
#[derive(Deserialize)]
pub(crate) struct Input {
    pub(super) operation: String,
    pub(super) context: ContextInput,
    pub(super) servers: Vec<Fixture>,
    pub(super) prompt: String,
    pub(super) resource: String,
    pub(super) call: CallInput,
}
#[derive(Deserialize)]
pub(super) struct Fixture {
    server: MCPServer,
    names: Vec<String>,
    fail: bool,
}
#[derive(Deserialize)]
pub(super) struct ContextInput {
    pub(super) mcp_servers: Option<Vec<String>>,
    pub(super) client_ip: Option<String>,
    pub(super) mcp_proxy_mode: bool,
    pub(super) wire_compat: Compat,
    pub(super) protocol_version: Option<String>,
    pub(super) trace_id: Option<String>,
}
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Compat {
    Legacy,
    Modern,
}
#[derive(Deserialize)]
pub(super) struct CallInput {
    pub(super) name: String,
    pub(super) arguments: BTreeMap<String, String>,
    outcome: Outcome,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Text,
    // snake_case would give http403, while the case files and the Python contract say http_403
    #[serde(rename = "http_403")]
    Http403,
    UpstreamAuth,
    MissingEnv,
}

pub(super) struct Replay<'input> {
    pub(super) input: &'input Input,
}

#[async_trait]
impl GatewayBackend for Replay<'_> {
    async fn list_tools(
        &self,
        call: ListingCall<'_>,
        _log_to_spendlogs: bool,
    ) -> Result<AggregateToolListing<MCPTool>, GatewayError> {
        let mut tools = Vec::new();
        let mut outcomes = Vec::new();
        for fixture in selected(self.input, call.names) {
            let key = get_server_prefix(&fixture.server, &PrefixPolicy::default());
            if fixture.fail {
                outcomes.push((
                    key,
                    ServerOutcome::Fault(ServerListFault {
                        tag: ListFaultCategory::Unreachable,
                        status_code: None,
                    }),
                ));
                continue;
            }
            let count = fixture.names.len();
            for name in &fixture.names {
                tools.push(tool_row(&add_server_prefix_to_name(name, &key, "-")));
            }
            outcomes.push((key, ServerOutcome::Ok(ServerListOk { tool_count: count })));
        }
        Ok(AggregateToolListing { tools, outcomes })
    }

    async fn discover(&self, kind: DiscoveryKind, call: ListingCall<'_>) -> DiscoveryItems {
        let mut items = DiscoveryItems::default();
        for fixture in selected(self.input, call.names) {
            if fixture.fail {
                continue;
            }
            let prefix = get_server_prefix(&fixture.server, &PrefixPolicy::default());
            for name in &fixture.names {
                let full = add_server_prefix_to_name(name, &prefix, "-");
                match kind {
                    DiscoveryKind::Prompts => items.prompts.push(Prompt {
                        name: full,
                        description: None,
                        arguments: None,
                        extra: serde_json::Map::new(),
                    }),
                    DiscoveryKind::Resources => items.resources.push(Resource {
                        name: full,
                        uri: "file:///item".to_owned(),
                        description: None,
                        mime_type: None,
                        extra: serde_json::Map::new(),
                    }),
                    DiscoveryKind::Templates => items.templates.push(ResourceTemplate {
                        name: full,
                        uri_template: "file:///{item}".to_owned(),
                        description: None,
                        mime_type: None,
                        extra: serde_json::Map::new(),
                    }),
                }
            }
        }
        items
    }

    async fn call_scope(&self, call: ScopedCall<'_>) -> Result<Vec<MCPServer>, GatewayError> {
        Ok(scope(self.input, call.names))
    }

    async fn request_scope(&self, call: ScopedCall<'_>) -> Result<Vec<MCPServer>, GatewayError> {
        Ok(scope(self.input, call.names))
    }

    async fn denial(&self, call: ScopedCall<'_>) -> GatewayError {
        let names = call.names.unwrap_or_default().join(", ");
        GatewayError::Http {
            status: 403,
            detail: json!({
                "error": format!("The key is not allowed to access the requested MCP servers: {names}"),
            }),
        }
    }

    async fn get_prompt(
        &self,
        _call: DetailCall<'_>,
        params: GetPromptRequestParams,
    ) -> Result<GetPromptResult, GatewayError> {
        let GetPromptRequestParams { name, .. } = params;
        Ok(GetPromptResult {
            description: Some("prompt".to_owned()),
            messages: vec![PromptMessage {
                role: PromptRole::User,
                content: json!({"type": "text", "text": format!("prompt/{name}")}),
            }],
            extra: serde_json::Map::new(),
        })
    }

    async fn read_resource(
        &self,
        _call: DetailCall<'_>,
        url: Url,
    ) -> Result<ReadResourceResult, GatewayError> {
        Ok(ReadResourceResult {
            contents: vec![ResourceContents {
                uri: url.to_string(),
                mime_type: None,
                text: Some("body".to_owned()),
                blob: None,
                extra: serde_json::Map::new(),
            }],
            extra: serde_json::Map::new(),
        })
    }

    async fn call_tool(
        &self,
        _call: ToolCall<'_>,
        _progress: Option<&dyn ProgressSink>,
    ) -> Result<ToolCallResult, GatewayError> {
        self.scripted()
    }

    async fn execute_tool(
        &self,
        _call: ExecuteCall<'_>,
        _progress: Option<&dyn ProgressSink>,
    ) -> Result<ToolCallResult, GatewayError> {
        self.scripted()
    }

    async fn dispatch_virtual(
        &self,
        _call: VirtualCall<'_>,
    ) -> Result<Option<CallToolResult>, GatewayError> {
        Ok(None)
    }

    async fn enrich_logging(&self, call: EnrichCall<'_>) -> Result<RequestData, GatewayError> {
        Ok(call.body)
    }
}

impl Replay<'_> {
    fn scripted(&self) -> Result<ToolCallResult, GatewayError> {
        match self.input.call.outcome {
            Outcome::Text => Ok(ToolCallResult::Complete(CallToolResult {
                content: vec![ContentBlock::Text(TextContent {
                    text: "called".to_owned(),
                    extra: Object::new(),
                })],
                is_error: false,
                structured_content: None,
                meta: None,
            })),
            Outcome::Http403 => Err(GatewayError::Http {
                status: 403,
                detail: json!("denied"),
            }),
            Outcome::UpstreamAuth => Err(GatewayError::UpstreamAuth(UpstreamAuthError {
                status_code: 401,
                www_authenticate: None,
                server_name: String::new(),
            })),
            Outcome::MissingEnv => Err(GatewayError::Other {
                error_type: "MCPMissingUserEnvVarsError".to_owned(),
                message: missing_env_message(),
            }),
        }
    }
}

fn selected<'input>(input: &'input Input, names: Option<&[String]>) -> Vec<&'input Fixture> {
    input
        .servers
        .iter()
        .filter(|fixture| {
            names.is_none_or(|wanted| wanted.iter().any(|name| answers(&fixture.server, name)))
        })
        .collect()
}

fn scope(input: &Input, names: Option<&[String]>) -> Vec<MCPServer> {
    selected(input, names)
        .into_iter()
        .map(|fixture| fixture.server.clone())
        .collect()
}

fn answers(server: &MCPServer, requested: &str) -> bool {
    let wanted = requested.to_lowercase();
    [&server.fields.server_id, &server.fields.name]
        .iter()
        .any(|known| known.to_lowercase() == wanted)
}

fn tool_row(name: &str) -> MCPTool {
    MCPTool {
        name: name.to_owned(),
        description: None,
        title: None,
        input_schema: BTreeMap::new(),
        output_schema: None,
        execution: None,
        annotations: None,
        icons: None,
        meta: None,
    }
}

fn missing_env_message() -> String {
    "Cannot connect to MCP server \"srv\".\n\nYour administrator configured this server to \
     require per-user variables, but you haven't set the following yet:\n- TOKEN\n\nSet your \
     credentials here:\nhttps://setup.example/credentials"
        .to_owned()
}
