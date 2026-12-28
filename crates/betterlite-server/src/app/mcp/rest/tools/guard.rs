use super::Ports;
use crate::proxy_logging::state::route_hooks::pre_call_hook;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::routes::{CallType, hook_call_type::HookCallType};
use betterlite_db::{budget_permission_rows::JsonData, mcp_stored_contracts::JsonValue};
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_server_mcp::mcp::{
    catalog_guard::guard::{CallerContext, GuardrailCallContext, GuardrailFailure, GuardrailHook},
    hook_payloads::{McpHookKwargs, to_llm::AuthGuardrails},
    tool_listing::alerts::{AlertRequest, AlertSender},
    tool_precheck::{data::synthetic_data, hooks::McpGuardrailHooks as _},
};
use std::{collections::BTreeMap, convert::Infallible, fmt::Display};

impl AlertSender for Ports {
    type Error = Infallible;
    async fn send(&self, request: AlertRequest<'_>) -> Result<(), Infallible> {
        tracing::warn!(
            alert_type = request.alert_type.as_str(),
            level = request.level,
            "{}",
            request.message
        );
        Ok(())
    }
}

fn failure(error: impl Display) -> GuardrailFailure {
    GuardrailFailure {
        exception_type: "MCPGuardrailError".to_owned(),
        exception_message: error.to_string(),
        detail_error: None,
    }
}

fn principal(caller: &CallerContext) -> Result<UserAPIKeyAuth, GuardrailFailure> {
    let fields = [
        ("api_key", &caller.api_key_hash),
        ("user_id", &caller.user_id),
        ("team_id", &caller.team_id),
        ("end_user_id", &caller.end_user_id),
    ]
    .into_iter()
    .filter_map(|(name, value)| {
        value
            .clone()
            .map(|text| (name.to_owned(), JsonData::String(text)))
    })
    .collect();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).map_err(failure)
}

fn kwargs(
    context: &GuardrailCallContext<'_>,
    caller: CallerContext,
) -> Result<McpHookKwargs, GuardrailFailure> {
    let schema = serde_json::to_value(context.input_schema)
        .and_then(serde_json::from_value)
        .map_err(failure)?;
    Ok(McpHookKwargs {
        name: context.tool_name.to_owned(),
        server_name: Some(context.server_name.to_owned()),
        mcp_rate_limit_server_name: Some(context.rate_limit_server_name.to_owned()),
        user_api_key_user_id: caller.user_id,
        user_api_key_team_id: caller.team_id,
        user_api_key_end_user_id: caller.end_user_id,
        user_api_key_hash: caller.api_key_hash,
        headers: context.headers.clone(),
        mcp_tool_description: Some(context.description.to_owned()),
        mcp_input_schema: Some(schema),
        ..McpHookKwargs::default()
    })
}

impl GuardrailHook for Ports {
    async fn pre_call_hook(
        &self,
        context: GuardrailCallContext<'_>,
    ) -> Result<Option<BTreeMap<String, JsonValue>>, GuardrailFailure> {
        let caller = context.caller.cloned().unwrap_or_default();
        let key = principal(&caller)?;
        let input = self.hooks.auth_guardrails();
        let policies = AuthGuardrails {
            policies: &input.policies,
            settings: input.settings,
        };
        let data = synthetic_data(&kwargs(&context, caller)?, &policies, None).map_err(failure)?;
        let output = Box::pin(pre_call_hook(
            &self.hooks.logging,
            &key,
            Some(data),
            HookCallType::Known(CallType::ListMcpTools),
            EndpointType::Generic,
        ))
        .await
        .map_err(failure)?;
        serde_json::to_value(output)
            .and_then(serde_json::from_value)
            .map_err(failure)
    }
}
