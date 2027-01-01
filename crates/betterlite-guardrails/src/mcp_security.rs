use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_core::api::responses_mcp_selection::tools::LITELLM_PROXY_PREFIX;
use indexmap::IndexMap;

use self::init::Violation;
use self::ports::RegisteredServers;
use crate::aim::input::text_field;
use crate::guardrail_base::GuardrailBase;
use crate::guardrail_base::contract::GuardrailContract;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_selection::gate::GuardrailSelection as _;
use crate::hook_registry::wire::MCP_SECURITY;
use crate::tool_permission::types::{object_list, object_mapping};

pub mod init;
pub mod ports;
mod tests;

pub struct McpSecurity {
    pub base: GuardrailBase,
    pub on_violation: Violation,
    pub registry: Arc<dyn RegisteredServers>,
}

impl GuardrailContract for McpSecurity {
    fn get_supported_event_hooks(&self) -> Option<Vec<GuardrailEventHooks>> {
        Some(vec![GuardrailEventHooks::PreCall])
    }
}

fn server_name(tool: &GuardrailValue) -> Option<&str> {
    let fields = object_mapping(tool)?;
    if text_field(fields, "type") != Some("mcp") {
        return None;
    }
    text_field(fields, "server_url")?
        .strip_prefix(LITELLM_PROXY_PREFIX)
        .filter(|name| !name.is_empty())
}

impl McpSecurity {
    pub async fn pre_call_hook(
        &self,
        data: &BTreeMap<String, GuardrailValue>,
        suppressed: &BTreeSet<String>,
    ) -> Result<(), GuardrailFailure> {
        if !self
            .base
            .should_run_guardrail(data, GuardrailEventHooks::PreCall, suppressed)?
        {
            return Ok(());
        }
        let Some(tools) = data.get("tools").and_then(object_list) else {
            return Ok(());
        };
        let mut requested: BTreeSet<_> = tools.iter().filter_map(server_name).collect();
        if requested.is_empty() {
            return Ok(());
        }
        let registered = self.registry.server_ids().await;
        requested.retain(|name| !registered.contains(*name));
        if requested.is_empty() {
            return Ok(());
        }
        let names: Vec<_> = requested.into_iter().collect();
        let listed = names.join(", ");
        let message = format!(
            "MCP Security: request references unregistered MCP server(s): {listed}. Only servers registered on this gateway are allowed."
        );
        match self.on_violation {
            Violation::Block => Err(block(&names, message)),
            Violation::Alert => {
                tracing::warn!("{message}");
                Ok(())
            }
        }
    }
}

fn block(names: &[&str], message: String) -> GuardrailFailure {
    let servers = names
        .iter()
        .map(|name| GuardrailValue::Text((*name).to_owned()))
        .collect();
    GuardrailFailure::HttpObject {
        status: 400,
        detail: IndexMap::from([
            (
                "error".to_owned(),
                GuardrailValue::Text("Violated guardrail policy".to_owned()),
            ),
            (
                "guardrail".to_owned(),
                GuardrailValue::Text(MCP_SECURITY.to_owned()),
            ),
            (
                "unregistered_servers".to_owned(),
                GuardrailValue::Array(servers),
            ),
            (
                "detection_message".to_owned(),
                GuardrailValue::Text(message),
            ),
        ]),
    }
}
