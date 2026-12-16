use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_auth::auth_end_users::object::EndUserObjectError;
use betterlite_config::sections::guardrail_identity::config_models::GuardrailConfigModelIdentity;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable;
use serde::Deserialize;

use self::ports::{AccessGroupServers, EndUserPermissions};
use crate::aim::input::text_field;
use crate::generic_guardrail_contracts::{GuardrailInputType, GuardrailToolParam};
use crate::guardrail_base::contract::GuardrailContract;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use crate::tool_permission::types::object_mapping;

pub mod init;
pub mod ports;
mod tests;

type Fields = BTreeMap<String, GuardrailValue>;
const USER_ID: &str = "user_api_key_end_user_id";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionConfig {
    pub optional_params: Option<GuardrailValue>,
}

impl GuardrailConfigModelIdentity for PermissionConfig {
    fn ui_friendly_name() -> &'static str {
        "MCP End User Permission"
    }
}

pub struct McpEndUserPermission {
    users: Arc<dyn EndUserPermissions>,
    groups: Arc<dyn AccessGroupServers>,
}

fn end_user_id(request: &Fields) -> Option<&str> {
    text_field(request, USER_ID).or_else(|| {
        ["litellm_metadata", "metadata"]
            .into_iter()
            .find_map(|key| {
                let metadata = object_mapping(request.get(key)?)?;
                text_field(metadata, USER_ID)
            })
    })
}

// Native Anthropic tools need no type field, whereas GuardrailApiInputs carries typed tools.
pub trait ToolDefinition {
    fn fields(&self) -> Option<&Fields>;
}

impl ToolDefinition for GuardrailValue {
    fn fields(&self) -> Option<&Fields> {
        object_mapping(self)
    }
}

impl ToolDefinition for GuardrailToolParam {
    fn fields(&self) -> Option<&Fields> {
        Some(&self.extra)
    }
}

fn tool_name(fields: &Fields) -> Option<&str> {
    fields
        .get("function")
        .and_then(object_mapping)
        .and_then(|function| text_field(function, "name"))
        .or_else(|| text_field(fields, "name"))
}

impl McpEndUserPermission {
    #[must_use]
    pub fn new(users: Arc<dyn EndUserPermissions>, groups: Arc<dyn AccessGroupServers>) -> Self {
        tracing::debug!("MCP End User Permission Guardrail initialized");
        Self { users, groups }
    }

    async fn permission(&self, request: &Fields) -> Option<LiteLLMObjectPermissionTable> {
        let user = end_user_id(request)?;
        match self.users.end_user(user).await {
            Ok(row) => row?.object_permission,
            Err(EndUserObjectError::NoDatabase) => None,
            Err(error) => {
                tracing::warn!(user, %error, "MCP guardrail: end-user lookup failed");
                None
            }
        }
    }

    pub async fn filter_tools<T: ToolDefinition + Send>(
        &self,
        tools: Option<&mut Vec<T>>,
        request: &Fields,
    ) {
        let Some(permission) = self.permission(request).await else {
            return;
        };
        let Some(definitions) = tools.filter(|items| !items.is_empty()) else {
            return;
        };
        let direct = permission.mcp_servers.0.unwrap_or_default();
        let groups = permission.mcp_access_groups.0.unwrap_or_default();
        if direct.is_empty() && groups.is_empty() {
            return;
        }
        let mut allowed: BTreeSet<_> = direct.into_iter().collect();
        allowed.extend(self.groups.servers(&groups).await);
        tracing::debug!(
            ?allowed,
            "MCP guardrail: end user restricted to MCP servers"
        );
        let mut removed = Vec::new();
        definitions.retain(|tool| {
            let Some(name) = tool.fields().and_then(tool_name) else {
                return true;
            };
            let Some((server, _action)) = name.split_once('-') else {
                return true;
            };
            if allowed.contains(server) {
                return true;
            }
            tracing::warn!(%server, %name, "MCP guardrail: removing unauthorized tool");
            removed.push(name.to_owned());
            false
        });
        if !removed.is_empty() {
            tracing::debug!(
                "MCP guardrail: removed {} unauthorized MCP tool(s): {removed:?}",
                removed.len()
            );
        }
    }
}

impl GuardrailContract for McpEndUserPermission {
    async fn apply_guardrail(
        &self,
        mut inputs: GuardrailApiInputs,
        request_data: &mut Fields,
        input_type: GuardrailInputType,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> Result<GuardrailApiInputs, GuardrailFailure> {
        if input_type == GuardrailInputType::Request {
            self.filter_tools(inputs.tools.as_mut(), request_data).await;
        }
        Ok(inputs)
    }

    fn get_supported_event_hooks(&self) -> Option<Vec<GuardrailEventHooks>> {
        Some(vec![GuardrailEventHooks::PreCall])
    }

    fn get_config_model(&self) -> Option<GuardrailValue> {
        Some(GuardrailValue::Object(BTreeMap::from([
            (
                "model".to_owned(),
                GuardrailValue::Text("MCPEndUserPermissionGuardrailConfigModel".to_owned()),
            ),
            (
                "ui_friendly_name".to_owned(),
                GuardrailValue::Text(PermissionConfig::ui_friendly_name().to_owned()),
            ),
        ])))
    }
}
