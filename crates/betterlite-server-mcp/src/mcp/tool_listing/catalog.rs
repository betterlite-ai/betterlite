use super::alerts::{AlertSender, AlertType, CatalogAlerts};
use crate::mcp::catalog_guard::description_overrides::apply_description_overrides;
use crate::mcp::catalog_guard::guard::{CallerContext, GuardrailHook, ScanContext};
use crate::mcp::catalog_guard::pin::pin_tool_catalog;
use crate::mcp::catalog_guard::prefix::PrefixPolicy as GuardPolicy;
use crate::mcp::catalog_guard::types::{MCPServer as GuardServer, MCPTool};
use crate::mcp::catalog_guard::{CatalogAlert, scan_tool_descriptions};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tools::schemas::McpTool;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

pub trait CatalogLogging: Sync {
    fn scan<'call>(
        &'call self,
        server: &'call GuardServer,
        tools: Vec<MCPTool>,
        drift: Option<CatalogAlert>,
    ) -> Pin<Box<dyn Future<Output = Vec<MCPTool>> + Send + 'call>>;
}

pub struct Logging<'call, H, S> {
    pub alerts: &'call CatalogAlerts,
    pub hook: &'call H,
    pub sender: &'call S,
    pub caller: Option<&'call CallerContext>,
    pub headers: &'call BTreeMap<String, String>,
    pub identity_headers: &'call [String],
    pub credential_headers: &'call [String],
    pub custom_key_header: Option<&'call str>,
    pub client_auth_header: &'call str,
}

impl<H: GuardrailHook + Sync, S: AlertSender> CatalogLogging for Logging<'_, H, S> {
    fn scan<'call>(
        &'call self,
        server: &'call GuardServer,
        tools: Vec<MCPTool>,
        drift: Option<CatalogAlert>,
    ) -> Pin<Box<dyn Future<Output = Vec<MCPTool>> + Send + 'call>> {
        Box::pin(async move {
            let identity = (server.server_id.as_str(), server.name.as_str());
            self.alerts
                .report(
                    identity,
                    AlertType::PinnedToolsChanged,
                    drift.as_ref(),
                    self.sender,
                )
                .await;
            let context = ScanContext {
                server,
                caller: self.caller,
                headers: self.headers,
                identity_header_names: self.identity_headers,
                custom_key_header_name: self.custom_key_header,
                client_side_auth_header_name: self.client_auth_header,
                upstream_credential_names: self.credential_headers,
            };
            let scan = scan_tool_descriptions(&tools, &context, self.hook).await;
            self.alerts
                .report(
                    identity,
                    AlertType::ToolDescriptionBlocked,
                    scan.alert(server).as_ref(),
                    self.sender,
                )
                .await;
            scan.served
        })
    }
}

pub async fn guard_catalog(
    server: &MCPServer,
    tools: Vec<McpTool>,
    policy: &PrefixPolicy,
    logging: Option<&dyn CatalogLogging>,
) -> Result<Vec<McpTool>, serde_json::Error> {
    let guard_tools = serde_json::from_slice::<Vec<MCPTool>>(&serde_json::to_vec(&tools)?)?;
    let (pinned, drift) = match &server.fields.pinned_tools {
        Some(pins) => pin_tool_catalog(&guard_tools, pins),
        None => (guard_tools, None),
    };
    let fields = &server.fields;
    let guard_server = GuardServer {
        server_id: fields.server_id.clone(),
        name: fields.name.clone(),
        alias: fields.alias.clone(),
        server_name: fields.server_name.clone(),
        short_prefix: fields.short_prefix.clone(),
        extra_headers: fields.extra_headers.clone().unwrap_or_default(),
        tool_name_to_description: fields.tool_name_to_description.clone().unwrap_or_default(),
    };
    let guard_policy = GuardPolicy {
        separator: policy.separator.clone(),
        short_prefix_enabled: policy.short_prefix_enabled,
    };
    let described = apply_description_overrides(&pinned, &guard_server, &guard_policy);
    let filtered = match logging {
        Some(handle) => {
            handle
                .scan(
                    &guard_server,
                    described,
                    drift.and_then(|value| value.alert(&guard_server)),
                )
                .await
        }
        None => described,
    };
    serde_json::from_slice(&serde_json::to_vec(&filtered)?)
}
