pub mod credentials;
mod dispatch;
pub mod error;
pub mod headers;
pub mod limits;
mod regular;
pub mod resolve;
mod retry;
mod session;
mod tasks;
mod tests;

use self::credentials::OAuthRead;
use self::limits::CallLimits;
use self::resolve::Lookup;
use crate::mcp::catalog_guard::headers::HeaderSanitizeContext;
use crate::mcp::hook_payloads::{GuardrailContext, ToolArguments};
use crate::mcp::ops_auth::byok::ByokChecks;
use crate::mcp::tool_precheck::hooks::McpGuardrailHooks;
use crate::mcp::tool_precheck::records::RequestLogger;
use crate::mcp::upstream_auth::{Headers, RawHeaders};
use crate::mcp::upstream_client::UpstreamClients;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::client::sdk_runtime::runtime::SdkRuntime;
use betterlite_mcp::client::tools::progress::ProgressHost;
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::tool_registry::registry::ToolRegistry;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use secrecy::SecretString;
use std::sync::Arc;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub struct ToolCalls<'deps, Store, Instructions> {
    pub lookup: Lookup<'deps>,
    pub clients: &'deps UpstreamClients,
    pub byok: ByokChecks<'deps, Store>,
    pub oauth: &'deps OAuthRead,
    pub limits: &'deps CallLimits,
    pub registry: &'deps ToolRegistry,
    pub runtime: Arc<SdkRuntime>,
    pub instructions: &'deps Instructions,
    pub tasks: TaskTracker,
}

pub struct ToolCall<'call, Host: ProgressHost> {
    pub server_name: &'call str,
    pub name: &'call str,
    pub arguments: ToolArguments,
    pub auth: Option<&'call UserAPIKeyAuth>,
    pub mcp_auth_header: Option<SecretString>,
    pub server_auth_headers: Option<&'call ServerAuthHeaders>,
    pub oauth2_headers: Option<&'call Headers>,
    pub raw_headers: &'call RawHeaders,
    pub hooks: Option<Arc<dyn McpGuardrailHooks>>,
    pub logging: Option<Arc<dyn RequestLogger>>,
    pub guardrail_context: Option<&'call GuardrailContext>,
    pub header_context: &'call HeaderSanitizeContext<'call>,
    pub client_ip: Option<&'call str>,
    pub root_path: &'call str,
    pub progress: Option<&'call Host>,
    pub cancelled: CancellationToken,
    pub wire_compat: WireCompat,
}
