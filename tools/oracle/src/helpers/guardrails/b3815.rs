use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_cache::payload::PayloadError;
use betterlite_auth::auth_end_users::object::EndUserObjectError;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::base::OnViolation;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::hook_registry::kind::HookKind;
use betterlite_guardrails::hook_registry::spec::{HookSettings, HookSpec};
use betterlite_guardrails::mcp_end_user_permission::McpEndUserPermission;
use betterlite_guardrails::mcp_end_user_permission::ports::{
    AccessGroupServers, EndUserPermissions,
};
use betterlite_guardrails::mcp_security::McpSecurity;
use betterlite_guardrails::mcp_security::init::initialize_mcp_security;
use betterlite_guardrails::mcp_security::ports::RegisteredServers;
use betterlite_mcp::access_group_servers;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::server_record::MCPServer;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;
use serde_json::json;
use tokio::runtime::Builder;

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PermissionCall {
    row: LiteLLMEndUserTable,
    lookup_failure: bool,
    request_data: BTreeMap<String, GuardrailValue>,
    tools: Vec<GuardrailValue>,
    servers: Vec<MCPServer>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct References {
    on_violation: Option<OnViolation>,
    servers: Vec<MCPServer>,
    tools: Vec<GuardrailValue>,
}

#[derive(Deserialize)]
#[serde(tag = "function", rename_all = "snake_case")]
pub(crate) enum Input {
    Permission(Box<PermissionCall>),
    Security(Box<References>),
}

struct CachedUser {
    row: LiteLLMEndUserTable,
    fail: bool,
}

#[async_trait]
impl EndUserPermissions for CachedUser {
    async fn end_user(
        &self,
        end_user_id: &str,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserObjectError> {
        if self.fail {
            let error = serde_json::Error::io(io::Error::other("cache read failed"));
            return Err(EndUserObjectError::CacheRead(PayloadError::Json(error)));
        }
        Ok((end_user_id == self.row.user_id).then(|| self.row.clone()))
    }
}

struct Servers(ServerRegistry);

impl Servers {
    fn new(servers: &[MCPServer]) -> Self {
        let settings = RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: true,
            internal_ip_ranges: None,
        };
        Self(ServerRegistry::new(settings, servers.to_vec(), Vec::new()))
    }
}

#[async_trait]
impl AccessGroupServers for Servers {
    async fn servers(&self, access_groups: &[String]) -> Vec<String> {
        // ast-grep-ignore: no-long-names
        access_group_servers::config_server_ids_for_access_groups(&self.0, access_groups)
    }
}

#[async_trait]
impl RegisteredServers for Servers {
    async fn server_ids(&self) -> BTreeSet<String> {
        self.0.get_all_mcp_server_ids()
    }
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().build()?;
        match input {
            Input::Permission(call) => {
                let guard = McpEndUserPermission::new(
                    Arc::new(CachedUser {
                        row: call.row.clone(),
                        fail: call.lookup_failure,
                    }),
                    Arc::new(Servers::new(&call.servers)),
                );
                let mut tools = call.tools.clone();
                runtime.block_on(guard.filter_tools(Some(&mut tools), &call.request_data));
                Ok(json!({"tools": tools}))
            }
            Input::Security(call) => {
                let guard = security(call.on_violation, &call.servers)?;
                let data = BTreeMap::from([(
                    "tools".to_owned(),
                    GuardrailValue::Array(call.tools.clone()),
                )]);
                match runtime.block_on(guard.pre_call_hook(&data, &BTreeSet::new())) {
                    Ok(()) => Ok(serde_json::to_value(data)?),
                    Err(GuardrailFailure::HttpObject { status, detail }) => {
                        Ok(json!({"status":status, "detail": detail}))
                    }
                    Err(error) => Err(error).or_value_error(),
                }
            }
        }
    }
}

fn security(
    action: Option<OnViolation>,
    servers: &[MCPServer],
) -> Result<McpSecurity, Box<HelperError>> {
    let params = serde_json::from_value::<LitellmParams>(json!({
        "guardrail": "mcp_security", "mode": "pre_call", "default_on": true, "on_violation": action
    }))?;
    let args = initialize_mcp_security(&params, Some("gateway")).or_config_error()?;
    let on_violation = args.on_violation;
    let spec = HookSpec {
        config: HookSettings::from_params(&params, "gateway"),
        kind: HookKind::McpSecurity(Box::new(args)),
    };
    Ok(McpSecurity {
        base: GuardrailBase::new(spec.settings(), true).or_config_error()?,
        on_violation,
        registry: Arc::new(Servers::new(servers)),
    })
}
