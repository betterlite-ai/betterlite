mod tests;
use super::Ports;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::post_call_hooks::PostCallServices;
use crate::guardrails::post_call_hooks::mcp_result::post_mcp_call_hook;
use crate::proxy_logging::state::route_hooks::pre_call_hook;
use crate::proxy_logging::{
    hook_ports::{a2a_text::A2aResponseText, deferral::PolicyDeferral, live::LiveGuardrails},
    state::callbacks::callbacks,
    stream_guardrails::stream_parts,
    translations::stream::stream_translations,
};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::routes::{CallType, hook_call_type::HookCallType};
use betterlite_db::{budget_permission_rows::JsonData, mcp_stored_contracts::JsonValue};
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::{
    catalog_guard::guard::{CallerContext, GuardrailCallContext, GuardrailFailure, GuardrailHook},
    hook_payloads::{GuardrailContext, McpHookKwargs, ToolArguments, to_llm::AuthGuardrails},
    ops_execution::{guardrails::PostCallGuardrails, types::RequestData},
    tool_listing::alerts::{AlertRequest, AlertSender},
    tool_precheck::{data::synthetic_data, hooks::McpGuardrailHooks as _},
};
use std::{collections::BTreeMap, convert::Infallible, fmt::Display, sync::Arc};
impl AlertSender for Ports {
    type Error = Infallible;
    async fn send(&self, request: AlertRequest<'_>) -> Result<(), Infallible> {
        let alert_type = request.alert_type.as_str();
        tracing::warn!(alert_type, level = request.level, "{}", request.message);
        Ok(())
    }
}

fn failure<E: Display>(error: E) -> GuardrailFailure {
    GuardrailFailure {
        exception_type: "MCPGuardrailError".to_owned(),
        exception_message: error.to_string(),
        detail_error: None,
    }
}

fn principal(caller: &CallerContext) -> Result<UserAPIKeyAuth, GuardrailFailure> {
    let mut fields = BTreeMap::new();
    for (name, value) in [
        ("api_key", &caller.api_key_hash),
        ("user_id", &caller.user_id),
        ("team_id", &caller.team_id),
        ("end_user_id", &caller.end_user_id),
    ] {
        if let Some(text) = value {
            fields.insert(name.to_owned(), JsonData::String(text.clone()));
        }
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).map_err(failure)
}

fn kwargs(
    context: &GuardrailCallContext<'_>,
    caller: CallerContext,
) -> Result<McpHookKwargs, GuardrailFailure> {
    let schema = convert(context.input_schema).map_err(failure)?;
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
        guardrail_context: GuardrailContext::default(),
        arguments: ToolArguments::new(),
        user_api_key_auth: None,
        user_api_key_request_route: None,
        incoming_bearer_token: None,
        model: None,
        extra_headers: None,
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
        convert(&output).map_err(failure)
    }
}

fn post_services(ports: &Ports) -> Result<PostCallServices, ProxyHookError> {
    let logging = &ports.hooks.logging;
    let parts = stream_parts(logging)
        .ok_or_else(|| ProxyHookError::Other("MCP guardrail pipeline unavailable".to_owned()))?;
    let live = Arc::new(LiveGuardrails {
        logging: Arc::downgrade(logging),
    });
    let translations = stream_translations(&ports.state, live)
        .map_err(|error| ProxyHookError::Other(error.to_string()))?;
    Ok(PostCallServices {
        pipelines: Arc::clone(&parts.pipelines),
        deferral: Arc::new(PolicyDeferral {
            policies: Arc::clone(&ports.hooks.policies),
            logging: Arc::downgrade(logging),
        }),
        deployments: parts.deployments.clone(),
        pipeline_callbacks: Arc::clone(&parts.pipeline_callbacks),
        a2a_text: Arc::new(A2aResponseText),
        stream_translation: Arc::new(translations),
    })
}
#[async_trait]
impl PostCallGuardrails for &Ports {
    async fn post_mcp_call(
        &self,
        result: CallToolResult,
        data: &RequestData,
        auth: Option<&UserAPIKeyAuth>,
    ) -> Result<CallToolResult, ProxyHookError> {
        let logging = &self.hooks.logging;
        let listed = callbacks(logging).await;
        let capabilities = logging.core.capability_cache.capabilities(&listed);
        if !capabilities.guardrails.has_guardrail {
            return Ok(result);
        }
        let services = post_services(self)?;
        let mut request = convert(data)?;
        let guarded = Box::pin(post_mcp_call_hook(
            &services,
            convert(&result)?,
            &mut request,
            auth,
            &capabilities,
        ))
        .await?;
        convert(&guarded)
    }
}
