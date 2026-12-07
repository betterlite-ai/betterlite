use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::mcp_client_resources::types::{
    GetPromptRequestParams, GetPromptResult, Prompt, ReadResourceResult, Resource, ResourceTemplate,
};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_mcp::client::tools::result::{
    CallToolResult, ContentBlock, TextContent, ToolCallResult,
};
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::faults::list_outcomes::AggregateToolListing;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::wire_compat::capabilities::versions::SpecVersion;
use betterlite_mcp::wire_compat::contracts::ProgressCallback;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_prompts::arguments::json::Object;
use chrono::{DateTime, FixedOffset};
use secrecy::SecretString;
use url::Url;

use crate::mcp::catalog_guard::types::MCPTool;
use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::ops_execution::types::RequestData;
use crate::mcp::ops_execution::virtual_dispatch::VirtualCall;
use crate::mcp::ops_gateway::backend::{
    DetailCall, EnrichCall, ExecuteCall, GatewayBackend, ListingCall, ScopedCall, ToolCall,
};
use crate::mcp::ops_gateway::context::{OperationContext, PrepareInput};
use crate::mcp::ops_gateway::dispatch::GatewayOperations;
use crate::mcp::ops_gateway::error::GatewayError;
use crate::mcp::ops_gateway::operation::ProgressSink;
use crate::mcp::ops_listing::backend::{DiscoveryItems, DiscoveryKind};
use crate::mcp::upstream_auth::{Headers, RawHeaders};

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Call {
    ListTools {
        log_to_spendlogs: bool,
        names: Option<Vec<String>>,
        client_ip: Option<String>,
        proxy_mode: bool,
        forwarded: Forwarded,
    },
    Discover {
        kind: &'static str,
        names: Option<Vec<String>>,
        proxy_mode: bool,
        forwarded: Forwarded,
    },
    CallScope {
        names: Option<Vec<String>>,
        forwarded: Forwarded,
    },
    RequestScope {
        names: Option<Vec<String>>,
        client_ip: Option<String>,
        forwarded: Forwarded,
    },
    Denial {
        names: Option<Vec<String>>,
        forwarded: Forwarded,
    },
    GetPrompt {
        server: String,
        prompt: String,
        arguments: Option<Vec<String>>,
        header_auth: bool,
        forwarded: Forwarded,
    },
    ReadResource {
        server: String,
        url: String,
        header_auth: bool,
        forwarded: Forwarded,
    },
    CallTool {
        name: String,
        arguments: Option<ToolArguments>,
        servers: Vec<String>,
        request_data: RequestData,
        wire_compat: WireCompat,
        progress: bool,
        forwarded: Forwarded,
    },
    ExecuteTool {
        name: String,
        servers: Vec<String>,
        requested_server_id: Option<String>,
        guardrail: bool,
        request_data: RequestData,
        wire_compat: WireCompat,
        start_time: DateTime<FixedOffset>,
        progress: bool,
        forwarded: Forwarded,
    },
    Virtual {
        name: String,
        arguments: Option<ToolArguments>,
        proxy_mode: bool,
        forwarded: Forwarded,
    },
    Enrich {
        body: RequestData,
        forwarded: Forwarded,
    },
}

// One credential a backend entry was handed, named so a test can say which ones arrived
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Credential {
    Auth,
    Token,
    ServerHeaders,
    Oauth,
}

// The request's credentials as one backend entry received them
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Forwarded {
    pub credentials: Vec<Credential>,
    pub raw_headers: usize,
    pub client_ip: Option<String>,
}

// The credential fields one backend call carries, before presence becomes a name
struct Credentials<'call> {
    auth: Option<&'call UserAPIKeyAuth>,
    token: Option<&'call SecretString>,
    server_headers: Option<&'call ServerAuthHeaders>,
    oauth: Option<&'call Headers>,
    raw_headers: &'call RawHeaders,
    client_ip: Option<&'call str>,
}

pub(super) struct Script {
    pub list_tools: Result<AggregateToolListing<MCPTool>, GatewayError>,
    pub prompts: Vec<Prompt>,
    pub resources: Vec<Resource>,
    pub templates: Vec<ResourceTemplate>,
    pub call_scope: Result<Vec<MCPServer>, GatewayError>,
    pub request_scope: Result<Vec<MCPServer>, GatewayError>,
    pub denial: GatewayError,
    pub get_prompt: Result<GetPromptResult, GatewayError>,
    pub read_resource: Result<ReadResourceResult, GatewayError>,
    pub call_tool: Result<ToolCallResult, GatewayError>,
    pub execute_tool: Result<ToolCallResult, GatewayError>,
    pub virtual_reply: Result<Option<CallToolResult>, GatewayError>,
    pub enriched: Option<RequestData>,
    pub enrich_error: Option<GatewayError>,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            list_tools: Ok(AggregateToolListing {
                tools: Vec::new(),
                outcomes: Vec::new(),
            }),
            prompts: Vec::new(),
            resources: Vec::new(),
            templates: Vec::new(),
            call_scope: Ok(Vec::new()),
            request_scope: Ok(Vec::new()),
            denial: GatewayError::Http {
                status: 403,
                detail: JsonValue::String("denied".to_owned()),
            },
            get_prompt: Ok(GetPromptResult::default()),
            read_resource: Ok(ReadResourceResult::default()),
            call_tool: Ok(text_tool_result("called")),
            execute_tool: Ok(text_tool_result("executed")),
            virtual_reply: Ok(None),
            enriched: None,
            enrich_error: None,
        }
    }
}

#[derive(Clone)]
pub(super) struct Fake {
    script: Arc<Script>,
    calls: Arc<Mutex<Vec<Call>>>,
}

// Which backend tool entry a call reached, so both share one scripted path
#[derive(Clone, Copy)]
enum Tool<'call> {
    Call(&'call ToolCall<'call>),
    Execute(&'call ExecuteCall<'call>),
}

impl Fake {
    pub(super) fn new(script: Script) -> Self {
        Self {
            script: Arc::new(script),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub(super) fn calls(&self) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, call: Call) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }

    fn record_get_prompt(&self, call: &DetailCall<'_>, params: GetPromptRequestParams) {
        self.record(detail_call(call, DetailRecord::Prompt(params)));
    }

    fn record_read_resource(&self, call: &DetailCall<'_>, url: Url) {
        self.record(detail_call(call, DetailRecord::Resource(url)));
    }

    async fn scripted(
        &self,
        tool: Tool<'_>,
        progress: Option<&dyn ProgressSink>,
    ) -> Result<ToolCallResult, GatewayError> {
        let (outcome, value, total) = match tool {
            Tool::Call(call) => {
                self.record(Call::CallTool {
                    name: call.name.to_owned(),
                    arguments: call.arguments.cloned(),
                    servers: server_names(call.allowed_servers),
                    request_data: call.request_data.clone(),
                    wire_compat: call.wire_compat,
                    progress: progress.is_some(),
                    forwarded: forwarded(&Credentials {
                        auth: call.auth,
                        token: call.mcp_auth_header,
                        server_headers: call.server_auth_headers,
                        oauth: call.oauth2_headers,
                        raw_headers: call.raw_headers,
                        client_ip: call.client_ip,
                    }),
                });
                (self.script.call_tool.clone(), 0.5, Some(1.0))
            }
            Tool::Execute(call) => {
                self.record(Call::ExecuteTool {
                    name: call.name.to_owned(),
                    servers: server_names(call.allowed_servers),
                    requested_server_id: call.requested_server_id.map(str::to_owned),
                    guardrail: call.guardrail_context.is_some(),
                    request_data: call.request_data.clone(),
                    wire_compat: call.wire_compat,
                    start_time: call.start_time,
                    progress: progress.is_some(),
                    forwarded: forwarded(&Credentials {
                        auth: call.auth,
                        token: call.mcp_auth_header,
                        server_headers: call.server_auth_headers,
                        oauth: call.oauth2_headers,
                        raw_headers: call.raw_headers,
                        client_ip: call.client_ip,
                    }),
                });
                (self.script.execute_tool.clone(), 0.25, None)
            }
        };
        if let Some(sink) = progress {
            sink.report(value, total).await;
        }
        outcome
    }
}

#[async_trait]
impl GatewayBackend for Fake {
    async fn list_tools(
        &self,
        call: ListingCall<'_>,
        log_to_spendlogs: bool,
    ) -> Result<AggregateToolListing<MCPTool>, GatewayError> {
        self.record(Call::ListTools {
            log_to_spendlogs,
            names: call.names.map(<[String]>::to_vec),
            client_ip: call.client_ip.map(str::to_owned),
            proxy_mode: call.proxy_mode,
            forwarded: forwarded(&Credentials {
                auth: call.headers.auth,
                token: call.headers.fallback,
                server_headers: call.headers.per_server,
                oauth: call.headers.oauth,
                raw_headers: call.headers.raw,
                client_ip: call.client_ip,
            }),
        });
        self.script.list_tools.clone()
    }

    async fn discover(&self, kind: DiscoveryKind, call: ListingCall<'_>) -> DiscoveryItems {
        let label = match kind {
            DiscoveryKind::Prompts => "prompts",
            DiscoveryKind::Resources => "resources",
            DiscoveryKind::Templates => "templates",
        };
        self.record(Call::Discover {
            kind: label,
            names: call.names.map(<[String]>::to_vec),
            proxy_mode: call.proxy_mode,
            forwarded: forwarded(&Credentials {
                auth: call.headers.auth,
                token: call.headers.fallback,
                server_headers: call.headers.per_server,
                oauth: call.headers.oauth,
                raw_headers: call.headers.raw,
                client_ip: call.client_ip,
            }),
        });
        match kind {
            DiscoveryKind::Prompts => DiscoveryItems {
                prompts: self.script.prompts.clone(),
                resources: Vec::new(),
                templates: Vec::new(),
            },
            DiscoveryKind::Resources => DiscoveryItems {
                prompts: Vec::new(),
                resources: self.script.resources.clone(),
                templates: Vec::new(),
            },
            DiscoveryKind::Templates => DiscoveryItems {
                prompts: Vec::new(),
                resources: Vec::new(),
                templates: self.script.templates.clone(),
            },
        }
    }

    async fn call_scope(&self, call: ScopedCall<'_>) -> Result<Vec<MCPServer>, GatewayError> {
        self.record(scoped_call(&call, ScopedRecord::Call));
        self.script.call_scope.clone()
    }

    async fn request_scope(&self, call: ScopedCall<'_>) -> Result<Vec<MCPServer>, GatewayError> {
        self.record(scoped_call(&call, ScopedRecord::Request));
        self.script.request_scope.clone()
    }

    async fn denial(&self, call: ScopedCall<'_>) -> GatewayError {
        self.record(scoped_call(&call, ScopedRecord::Denial));
        self.script.denial.clone()
    }

    async fn get_prompt(
        &self,
        call: DetailCall<'_>,
        params: GetPromptRequestParams,
    ) -> Result<GetPromptResult, GatewayError> {
        self.record_get_prompt(&call, params);
        self.script.get_prompt.clone()
    }

    async fn read_resource(
        &self,
        call: DetailCall<'_>,
        url: Url,
    ) -> Result<ReadResourceResult, GatewayError> {
        self.record_read_resource(&call, url);
        self.script.read_resource.clone()
    }

    async fn call_tool(
        &self,
        call: ToolCall<'_>,
        progress: Option<&dyn ProgressSink>,
    ) -> Result<ToolCallResult, GatewayError> {
        self.scripted(Tool::Call(&call), progress).await
    }

    async fn execute_tool(
        &self,
        call: ExecuteCall<'_>,
        progress: Option<&dyn ProgressSink>,
    ) -> Result<ToolCallResult, GatewayError> {
        self.scripted(Tool::Execute(&call), progress).await
    }

    async fn dispatch_virtual(
        &self,
        call: VirtualCall<'_>,
    ) -> Result<Option<CallToolResult>, GatewayError> {
        self.record(Call::Virtual {
            name: call.name.to_owned(),
            arguments: call.arguments.cloned(),
            proxy_mode: call.mcp_proxy_mode,
            forwarded: forwarded(&Credentials {
                auth: call.auth,
                token: None,
                server_headers: None,
                oauth: None,
                raw_headers: call.raw_headers,
                client_ip: call.client_ip,
            }),
        });
        self.script.virtual_reply.clone()
    }

    async fn enrich_logging(&self, call: EnrichCall<'_>) -> Result<RequestData, GatewayError> {
        self.record(Call::Enrich {
            body: call.body.clone(),
            forwarded: forwarded(&Credentials {
                auth: Some(call.auth),
                token: None,
                server_headers: None,
                oauth: None,
                raw_headers: call.raw_headers,
                client_ip: call.client_ip,
            }),
        });
        if let Some(error) = &self.script.enrich_error {
            return Err(error.clone());
        }
        // add_litellm_data_to_request returns the body's data plus the request metadata
        let mut enriched = call.body;
        if let Some(extra) = &self.script.enriched {
            enriched.extend(extra.clone());
        }
        Ok(enriched)
    }
}

fn server_names(servers: &[MCPServer]) -> Vec<String> {
    servers
        .iter()
        .map(|server| server.fields.name.clone())
        .collect()
}

fn forwarded(credentials: &Credentials<'_>) -> Forwarded {
    let mut present = Vec::new();
    if credentials.auth.is_some() {
        present.push(Credential::Auth);
    }
    if credentials.token.is_some() {
        present.push(Credential::Token);
    }
    if credentials.server_headers.is_some() {
        present.push(Credential::ServerHeaders);
    }
    if credentials.oauth.is_some() {
        present.push(Credential::Oauth);
    }
    Forwarded {
        credentials: present,
        raw_headers: credentials.raw_headers.len(),
        client_ip: credentials.client_ip.map(str::to_owned),
    }
}

// A scoped or detail call carries the auth, raw headers and client ip but no token, server headers or oauth headers
fn sourced_forwarded(
    auth: Option<&UserAPIKeyAuth>,
    raw_headers: &RawHeaders,
    client_ip: Option<&str>,
) -> Forwarded {
    forwarded(&Credentials {
        auth,
        token: None,
        server_headers: None,
        oauth: None,
        raw_headers,
        client_ip,
    })
}

// The three scoped calls record the same fields under different names
enum ScopedRecord {
    Call,
    Request,
    Denial,
}

fn scoped_call(call: &ScopedCall<'_>, kind: ScopedRecord) -> Call {
    let names = call.names.map(<[String]>::to_vec);
    let client_ip = call.client_ip;
    let carried = sourced_forwarded(call.auth, &[], client_ip);
    match kind {
        ScopedRecord::Call => Call::CallScope {
            names,
            forwarded: carried,
        },
        ScopedRecord::Request => Call::RequestScope {
            names,
            client_ip: client_ip.map(str::to_owned),
            forwarded: carried,
        },
        ScopedRecord::Denial => Call::Denial {
            names,
            forwarded: carried,
        },
    }
}

// The two detail calls record the same server, prepared-header and credential fields
enum DetailRecord {
    Prompt(GetPromptRequestParams),
    Resource(Url),
}

fn detail_call(call: &DetailCall<'_>, kind: DetailRecord) -> Call {
    let server = call.server.fields.name.clone();
    let header_auth = call.headers.auth.is_some();
    let carried = sourced_forwarded(call.auth, call.raw_headers, call.client_ip);
    match kind {
        DetailRecord::Prompt(params) => Call::GetPrompt {
            server,
            prompt: params.name,
            arguments: params
                .arguments
                .map(|values| values.into_keys().collect::<Vec<_>>()),
            header_auth,
            forwarded: carried,
        },
        DetailRecord::Resource(url) => Call::ReadResource {
            server,
            url: url.to_string(),
            header_auth,
            forwarded: carried,
        },
    }
}

// The named base for a scripted case: every field is named above, so a test adds only what it scripts
pub(super) fn script() -> Script {
    Script::default()
}

pub(super) fn text_tool_result(text: &str) -> ToolCallResult {
    ToolCallResult::Complete(CallToolResult {
        content: vec![ContentBlock::Text(TextContent {
            text: text.to_owned(),
            extra: Object::new(),
        })],
        is_error: false,
        structured_content: None,
        meta: None,
    })
}

pub(super) fn operations(fake: &Fake) -> GatewayOperations<Fake> {
    GatewayOperations::new(
        fake.clone(),
        vec![SpecVersion::Nov2024, SpecVersion::Nov2025],
        PrefixPolicy::default(),
    )
}

pub(super) fn context() -> OperationContext {
    OperationContext::default()
}

pub(super) fn prepare_input() -> PrepareInput {
    PrepareInput {
        user_api_key_auth: None,
        mcp_auth_header: None,
        mcp_servers: None,
        mcp_server_auth_headers: None,
        oauth2_headers: None,
        raw_headers: None,
        client_ip: None,
        mcp_proxy_mode: false,
        wire_compat: WireCompat::Legacy,
        protocol_version: None,
    }
}

pub(super) fn auth(fields: &str) -> UserAPIKeyAuth {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).unwrap()
}

pub(super) fn server(name: &str) -> MCPServer {
    serde_json::from_str(&format!(
        r#"{{"server_id":"{name}","name":"{name}","transport":"http"}}"#
    ))
    .unwrap()
}

pub(super) fn tool(name: &str, description: &str) -> MCPTool {
    serde_json::from_str(&format!(
        r#"{{"name":"{name}","description":"{description}","inputSchema":{{}}}}"#
    ))
    .unwrap()
}

pub(super) fn prompt(name: &str) -> Prompt {
    serde_json::from_str(&format!(r#"{{"name":"{name}"}}"#)).unwrap()
}

pub(super) fn resource(uri: &str) -> Resource {
    serde_json::from_str(&format!(r#"{{"uri":"{uri}","name":"{uri}"}}"#)).unwrap()
}

pub(super) fn template(uri: &str) -> ResourceTemplate {
    serde_json::from_str(&format!(r#"{{"uriTemplate":"{uri}","name":"{uri}"}}"#)).unwrap()
}

#[derive(Clone, Default)]
pub(super) struct Progress {
    seen: Arc<Mutex<Vec<(f64, Option<f64>)>>>,
}

impl Progress {
    pub(super) fn seen(&self) -> Vec<(f64, Option<f64>)> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ProgressCallback for Progress {
    fn report(&self, progress: f64, total: Option<f64>) -> impl Future<Output = ()> + Send {
        let seen = Arc::clone(&self.seen);
        async move {
            seen.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((progress, total));
        }
    }
}
