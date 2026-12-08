use betterlite_mcp::client::sessions::negotiate::Implementation as WireImplementation;
use betterlite_mcp::wire_compat::capabilities::discovery::{
    InitializeResult as WireInitializeResult, ListChangedCapability, ResourcesCapability,
    ServerCapabilities as WireServerCapabilities,
};
use betterlite_mcp::wire_compat::capabilities::policy::{GatewayVersionPolicy, VersionRequest};
use betterlite_prompts::arguments::json::Object;
use rmcp::model::{
    ErrorData, Implementation, InitializeRequestParams, InitializeResult, PromptsCapability,
    ProtocolVersion, ResourcesCapability as ModelResourcesCapability, ServerCapabilities,
    ToolsCapability,
};

use super::{convert, version_error};

mod tests;

// utils.py's two constants for the Server LiteLLM builds once
pub const LITELLM_MCP_SERVER_NAME: &str = "litellm-mcp-server";
pub const LITELLM_MCP_SERVER_VERSION: &str = "1.0.0";

#[derive(Clone, Debug, Default)]
pub struct InitOverrides {
    pub instructions: Option<String>,
    pub server_name: Option<String>,
    pub proxy_mode: bool,
}

// _gateway_create_initialization_options: the Server's own identity and capabilities
#[must_use]
pub fn information(overrides: &InitOverrides) -> InitializeResult {
    let mut options = InitializeResult::new(server_capabilities(overrides));
    options.protocol_version = ProtocolVersion::LATEST_WITH_INITIALIZE;
    options.server_info = Implementation::new(
        overrides
            .server_name
            .as_deref()
            .unwrap_or(LITELLM_MCP_SERVER_NAME),
        LITELLM_MCP_SERVER_VERSION,
    );
    options.instructions.clone_from(&overrides.instructions);
    options
}

// initialize: negotiate the revision, then replace the capabilities with the discovery answer
pub fn initialize_result(
    policy: &GatewayVersionPolicy,
    request: &InitializeRequestParams,
    overrides: &InitOverrides,
) -> Result<InitializeResult, ErrorData> {
    let params: Object = convert(request)?;
    let negotiated = policy
        .negotiate(VersionRequest::Initialize { params: &params })
        .map_err(version_error)?;
    let initialized = WireInitializeResult {
        protocol_version: negotiated.to_owned(),
        capabilities: wire_capabilities(overrides),
        server_info: WireImplementation {
            name: overrides
                .server_name
                .as_deref()
                .unwrap_or(LITELLM_MCP_SERVER_NAME)
                .to_owned(),
            version: LITELLM_MCP_SERVER_VERSION.to_owned(),
        },
        instructions: overrides.instructions.clone(),
    };
    convert(&policy.apply_initialize(initialized))
}

// The capabilities get_capabilities derives from the registered handlers; proxy mode removes two
fn wire_capabilities(overrides: &InitOverrides) -> WireServerCapabilities {
    let list_changed = ListChangedCapability {
        list_changed: Some(false),
    };
    WireServerCapabilities {
        tools: Some(list_changed),
        prompts: (!overrides.proxy_mode).then_some(ListChangedCapability {
            list_changed: Some(false),
        }),
        resources: (!overrides.proxy_mode).then_some(ResourcesCapability {
            subscribe: Some(false),
            list_changed: Some(false),
        }),
        extensions: None,
    }
}

fn server_capabilities(overrides: &InitOverrides) -> ServerCapabilities {
    let mut capabilities = ServerCapabilities::default();
    let mut tools = ToolsCapability::default();
    tools.list_changed = Some(false);
    capabilities.tools = Some(tools);
    if overrides.proxy_mode {
        return capabilities;
    }
    let mut prompts = PromptsCapability::default();
    prompts.list_changed = Some(false);
    capabilities.prompts = Some(prompts);
    let mut resources = ModelResourcesCapability::default();
    resources.subscribe = Some(false);
    resources.list_changed = Some(false);
    capabilities.resources = Some(resources);
    capabilities
}
