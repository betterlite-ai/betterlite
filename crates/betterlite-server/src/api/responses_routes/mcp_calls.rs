use super::{dispatch::Dispatched, handler::placed, provider::Provider};
use crate::app::mcp::llm_tools::{McpLlmTools, logging::state};
use crate::app::mcp::state::McpState;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::{
    api_boundaries::ApiLimits,
    responses_create::{
        bridge::Created, call::ResponsesCreateCall, interception::CreateInterception,
    },
    responses_json::value_from_prompt,
    responses_mcp_discovery::service::ResponsesMcpDiscovery as Discovery,
    responses_mcp_dispatch::{
        GatewayCreate,
        adapter::FollowUpError,
        gateway_ports::{GatewayInitialProvider, OwnedMcpExecute},
        interception::{DispatchInterception, NoFileSearch},
        records::{DispatchCall, DispatchSettings},
    },
    responses_mcp_execute::{ResponsesMcpExecuteInput, error::ExecuteError, records::CallContext},
    responses_mcp_results::McpToolResult,
    responses_mcp_stream_loop::records::ToolExecutor,
    responses_mcp_stream_round::{
        error::StreamError,
        log::NoLog,
        provider::{InitialAnswer, InitialProvider},
    },
    responses_provider_selection::ParameterMap,
};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_sdk::mcp_loop::gateway_principal;
use indexmap::indexmap;
use rust_decimal::Decimal;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub(super) enum RoundError {
    #[error(transparent)]
    Request(#[from] FollowUpError),
    #[error(transparent)]
    Dispatch(#[from] DispatchError),
    #[error(transparent)]
    Logging(#[from] ExecuteError),
}

#[async_trait]
impl GatewayCreate for Provider {
    type Error = RoundError;
    async fn create(&self, call: &DispatchCall) -> Result<Created<()>, RoundError> {
        let create = call.create_call().map_err(FollowUpError::CreateCall)?;
        let request = placed(create, &self.deployment);
        let area = McpState::shared(&self.server);
        let data = indexmap! {
            "model".to_owned() => Json::Text(call.model.clone()),
            "call_type".to_owned() => Json::Text("aresponses".to_owned()),
            "litellm_call_id".to_owned() => Json::Text((area.id)().to_string()),
            "stream".to_owned() => request.stream.map_or(Json::Null, Json::Bool),
        };
        let log = state(&self.server, &data, (area.now)(), area.id)?;
        Ok(Box::pin(Dispatched::new(self.mcp_round(), log).execute(request)).await?)
    }
}
#[async_trait]
impl InitialProvider for Provider {
    async fn create_initial(&self, params: &ParameterMap) -> Result<InitialAnswer, StreamError> {
        GatewayInitialProvider { create: self }
            .create_initial(params)
            .await
    }
}

// B955 reads presence from metadata. The key itself, including its non-serializable access markers, stays on the ports.
pub(super) fn admitted(
    call: &ResponsesCreateCall,
    gateway: &dyn CreateInterception<()>,
) -> Option<ResponsesCreateCall> {
    let tools = call.tools.as_deref().unwrap_or_default();
    if !tools
        .iter()
        .any(|tool| gateway.mcp_requested(Some(&[value_from_prompt(&tool.0)])))
    {
        return None;
    }
    let mut copy = call.clone();
    copy.kwargs.shift_remove("user_api_key_auth");
    let empty = || JsonValue::Object(ParameterMap::new());
    let bucket = copy
        .kwargs
        .entry("litellm_metadata".to_owned())
        .or_insert_with(empty);
    if let JsonValue::Object(fields) = bucket {
        fields.insert("user_api_key_auth".to_owned(), empty());
    }
    Some(copy)
}

struct Execution(OwnedMcpExecute, UserAPIKeyAuth);

#[async_trait]
impl ToolExecutor for Execution {
    async fn execute_tools(
        &self,
        input: &ResponsesMcpExecuteInput<'_>,
    ) -> Result<Vec<McpToolResult>, ExecuteError> {
        let original = input.context;
        let mut key = self.1.clone();
        let context = CallContext {
            principal: gateway_principal(&mut key)
                .map_err(|source| ExecuteError::Metadata { source })?,
            auth: Some(key),
            call_id: original.call_id.clone(),
            trace_id: original.trace_id.clone(),
            tags: original.tags.clone(),
            guardrail_context: original.guardrail_context.clone(),
            proxy_logging: original.proxy_logging,
            key_header_name: original.key_header_name.clone(),
            upstream_header_names: original.upstream_header_names.clone(),
        };
        self.0
            .execute_tools(&ResponsesMcpExecuteInput {
                context: &context,
                ..*input
            })
            .await
    }
}

pub(super) async fn interception(provider: &Provider) -> impl CreateInterception<()> {
    let area = McpState::shared(&provider.server);
    let mut ports: McpLlmTools = McpLlmTools::from_state(&provider.server);
    ports.snapshot(&area).await;
    ports.key = Some(Arc::new(provider.auth.clone()));
    let limits = ApiLimits::default();
    let execution = OwnedMcpExecute {
        port: Arc::new(ports.clone()),
        logging: Arc::new(ports.clone()),
        settings: ports.execution,
        limits,
        prefixes: area.core.registry.prefixes.clone(),
        timeout: provider.deployment.timeout,
    };
    let (id, now) = (area.id, area.now);
    let (listing, registry, settings) = (ports.clone(), ports.clone(), ports.settings.clone());
    let discovery = Discovery::new(listing, ports.clone(), registry, settings, limits);
    DispatchInterception {
        create: provider.clone(),
        search: None::<(NoFileSearch, NoFileSearch)>,
        discovery,
        executor: Arc::new(Execution(execution, provider.auth.clone())),
        provider: Arc::new(provider.clone()),
        round_log: Arc::new(NoLog),
        ids: Arc::new(move || id().simple().to_string()),
        clock: Arc::new(move || Decimal::from(now().timestamp())),
        settings: DispatchSettings {
            client_side_auth_header_name: ports.settings.header_name.clone(),
        },
        proxy_logging: true,
        key_header_name: ports.scan.custom_key_header_name.clone(),
        upstream_header_names: ports.scan.upstream_credential_names.clone(),
        limits,
        timeout: provider.deployment.timeout,
        toolsets: ports,
    }
}
