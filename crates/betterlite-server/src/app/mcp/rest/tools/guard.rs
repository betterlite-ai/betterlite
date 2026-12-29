mod tests;
use super::{Ports, ProxyLoggingHooks, ScanSettings};
use crate::alerting::runtime::error::AlertRuntimeError;
use crate::api::mcp_rest_tools::facts::CallerFacts;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::post_call_hooks::PostCallServices;
use crate::guardrails::post_call_hooks::mcp_result::post_mcp_call_hook;
use crate::guardrails::pre_call_hook::walk::ports::{PreCallMode, PreCallRequest};
use crate::proxy_logging::{
    hook_ports::{a2a_text::A2aResponseText, deferral::PolicyDeferral, live::LiveGuardrails},
    state::callbacks::callbacks,
    stream_guardrails::stream_parts,
    translations::stream::stream_translations,
};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_core::routes::{CallType, hook_call_type::HookCallType};
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::alert_dispatch::{Alert, AlertLevel};
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::{
    catalog_guard::guard::{GuardrailCallContext, GuardrailFailure, GuardrailHook},
    hook_payloads::{GuardrailContext, McpHookKwargs, ToolArguments, to_llm::AuthGuardrails},
    ops_execution::{guardrails::PostCallGuardrails, types::RequestData},
    tool_listing::alerts::{AlertRequest, AlertSender, AlertType as CatalogAlert},
    tool_listing::catalog::Logging,
    tool_precheck::{
        data::synthetic_data,
        hooks::{AuthGuardrailsInputs, McpGuardrailHooks},
        records::{RequestLogger, record_guardrail_evals},
    },
};
use indexmap::IndexMap;
use opentelemetry::{Context, context::FutureExt as _};
use std::sync::{Arc, PoisonError};
use std::{collections::BTreeMap, fmt::Display};
impl AlertSender for Ports {
    type Error = AlertRuntimeError<TransportError>;
    async fn send(&self, request: AlertRequest<'_>) -> Result<(), Self::Error> {
        let alert_type = match request.alert_type {
            CatalogAlert::PinnedToolsChanged => AlertType::McpPinnedToolsChanged,
            CatalogAlert::ToolDescriptionBlocked => AlertType::McpToolDescriptionBlocked,
        };
        let empty = IndexMap::new();
        let alert = Alert {
            message: request.message,
            level: AlertLevel::Medium,
            alert_type,
            alerting_metadata: &empty,
            user_info: None,
            request_model: None,
            api_base: None,
            kwargs: &empty,
        };
        self.hooks.logging.slack_alerting().send_alert(alert).await
    }
}

fn failure<E>(error: E) -> GuardrailFailure
where
    E: Display,
{
    GuardrailFailure {
        exception_type: "MCPGuardrailError".to_owned(),
        exception_message: error.to_string(),
        detail_error: None,
    }
}

pub(super) struct Guard<'call>(
    pub Arc<ProxyLoggingHooks>,
    pub Option<&'call UserAPIKeyAuth>,
);
pub(super) fn catalog_log<'call>(
    ports: &'call Ports,
    hook: &'call Guard<'call>,
    headers: &'call BTreeMap<String, String>,
    scan: &'call ScanSettings,
) -> Logging<'call, Guard<'call>, Ports> {
    Logging {
        alerts: &ports.alerts,
        hook,
        sender: ports,
        caller: None,
        headers,
        identity_headers: &scan.identity_header_names,
        credential_headers: &scan.upstream_credential_names,
        custom_key_header: scan.custom_key_header_name.as_deref(),
        client_auth_header: &scan.client_side_auth_header_name,
    }
}

fn kwargs(
    context: &GuardrailCallContext<'_>,
    auth: Option<&UserAPIKeyAuth>,
) -> Result<McpHookKwargs, GuardrailFailure> {
    let caller = match auth {
        Some(key) => CallerFacts::read(key).map_err(failure)?,
        None => CallerFacts::default(),
    };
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
        user_api_key_auth: auth.map(convert).transpose().map_err(failure)?,
        user_api_key_request_route: None,
        incoming_bearer_token: None,
        model: None,
        extra_headers: None,
    })
}
impl GuardrailHook for Guard<'_> {
    async fn pre_call_hook(
        &self,
        context: GuardrailCallContext<'_>,
    ) -> Result<Option<BTreeMap<String, JsonValue>>, GuardrailFailure> {
        let input = self.0.auth_guardrails();
        let registry = &input.policies;
        let policies = AuthGuardrails {
            policies: registry,
            settings: input.settings,
        };
        let data = synthetic_data(&kwargs(&context, self.1)?, &policies, None).map_err(failure)?;
        let logging = &self.0.logging;
        let installed = logging.pre_call.read();
        let runner = installed.unwrap_or_else(PoisonError::into_inner).clone();
        let Some(hook) = runner else {
            return convert(&data).map(Some).map_err(failure);
        };
        let request = PreCallRequest {
            call_type: HookCallType::Known(CallType::ListMcpTools),
            mode: PreCallMode::GuardrailsOnly,
            endpoint_type: EndpointType::Generic,
            logging: None,
        };
        let listed = callbacks(logging).await;
        let output = Box::pin(hook.run(self.1, Some(data), &listed, request)).await;
        convert(&output.map_err(failure)?).map_err(failure)
    }
}

fn post_services(ports: &Ports) -> Result<PostCallServices, ProxyHookError> {
    let logging = &ports.hooks.logging;
    let stream = stream_parts(logging)
        .ok_or_else(|| ProxyHookError::Other("MCP guardrail pipeline unavailable".to_owned()))?;
    let live = Arc::new(LiveGuardrails {
        logging: Arc::downgrade(logging),
    });
    let translations = stream_translations(&ports.state, live)
        .map_err(|error| ProxyHookError::Other(error.to_string()))?;
    Ok(PostCallServices {
        pipelines: Arc::clone(&stream.pipelines),
        deferral: Arc::new(PolicyDeferral {
            policies: Arc::clone(&ports.hooks.policies),
            logging: Arc::downgrade(logging),
        }),
        deployments: stream.deployments.clone(),
        pipeline_callbacks: Arc::clone(&stream.pipeline_callbacks),
        a2a_text: Arc::new(A2aResponseText),
        stream_translation: Arc::new(translations),
    })
}
pub(super) struct Post<'call>(pub &'call Ports, pub Option<&'call dyn RequestLogger>);
#[async_trait]
impl PostCallGuardrails for Post<'_> {
    async fn post_mcp_call(
        &self,
        result: CallToolResult,
        request_data: &RequestData,
        auth: Option<&UserAPIKeyAuth>,
    ) -> Result<CallToolResult, ProxyHookError> {
        let logging = &self.0.hooks.logging;
        let listed = callbacks(logging).await;
        let capabilities = logging.core.capability_cache.capabilities(&listed);
        if !capabilities.guardrails.has_guardrail {
            return Ok(result);
        }
        let services = post_services(self.0)?;
        let mut request = convert(request_data)?;
        let guarded = Box::pin(post_mcp_call_hook(
            &services,
            convert(&result)?,
            &mut request,
            auth,
            &capabilities,
        ))
        .await;
        record_guardrail_evals(&request, self.1);
        convert(&guarded?)
    }
}

use betterlite_openai::openai_base_config::Object;

pub(super) struct CallHooks {
    pub proxy: Arc<ProxyLoggingHooks>,
    pub logger: Option<Arc<dyn RequestLogger>>,
}
#[async_trait]
impl McpGuardrailHooks for CallHooks {
    fn auth_guardrails(&self) -> AuthGuardrailsInputs {
        self.proxy.auth_guardrails()
    }

    async fn pre_call(
        &self,
        key: Option<&UserAPIKeyAuth>,
        data: &mut Object,
    ) -> Result<(), ProxyHookError> {
        let logging = &self.proxy.logging;
        let installed = logging
            .pre_call
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(hook) = installed else {
            return self.proxy.pre_call(key, data).await;
        };
        // Keep the mutable request on errors so precheck can copy a blocking evaluation.
        let request = PreCallRequest {
            call_type: HookCallType::Known(CallType::CallMcpTool),
            mode: PreCallMode::Full,
            endpoint_type: EndpointType::Generic,
            logging: None,
        };
        let listed = callbacks(logging).await;
        let context = Context::current_with_value(self.logger.as_ref().map(Arc::clone));
        Box::pin(hook.run_mut(key, Some(data), &listed, request))
            .with_context(context)
            .await
    }

    async fn during_call(
        &self,
        key: Option<&UserAPIKeyAuth>,
        data: &mut Object,
    ) -> Result<(), ProxyHookError> {
        self.proxy.during_call(key, data).await
    }
}
