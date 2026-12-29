use super::{chat::BridgedReply, dispatch::Dispatched, handler::placed, provider::Provider};
use crate::app::mcp::llm_tools::{McpLlmTools, logging::state};
use crate::app::mcp::state::McpState;
use async_trait::async_trait;
use betterlite_core::api::request_principal_metadata::{PrincipalFacts, principal::logged_api_key};
use betterlite_core::api::{
    api_boundaries::ApiLimits,
    responses_create::{
        bridge::Created, call::ResponsesCreateCall, interception::CreateInterception,
    },
    responses_json::value_from_prompt,
    responses_mcp_discovery::service::ResponsesMcpDiscovery,
    responses_mcp_dispatch::{
        GatewayCreate,
        adapter::FollowUpError,
        gateway_ports::{GatewayInitialProvider, OwnedMcpExecute},
        interception::{DispatchInterception, NoFileSearch},
        records::{DispatchCall, DispatchSettings},
    },
    responses_mcp_execute::error::ExecuteError,
    responses_mcp_stream_round::{
        error::StreamError,
        log::NoLog,
        provider::{InitialAnswer, InitialProvider},
    },
    responses_provider_selection::ParameterMap,
};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_server_mcp::mcp::ops_scoping::denial::ErrorDetail;
use rust_decimal::Decimal;
use std::sync::{Arc, OnceLock};

pub(super) type Denied = Arc<OnceLock<ErrorDetail>>;

#[derive(Debug, thiserror::Error)]
pub(super) enum RoundError {
    #[error(transparent)]
    Request(#[from] FollowUpError),
    #[error(transparent)]
    Dispatch(#[from] DispatchError),
    #[error(transparent)]
    Logging(#[from] ExecuteError),
    #[error("invalid MCP round metadata")]
    Json(#[from] serde_json::Error),
}

#[async_trait]
impl GatewayCreate for Provider {
    type Error = RoundError;
    async fn create(&self, call: &DispatchCall) -> Result<Created<()>, RoundError> {
        let create = call.create_call().map_err(FollowUpError::CreateCall)?;
        let request = placed(create, &self.deployment);
        let mut nested = self.clone();
        nested.bridged = BridgedReply::default();
        let area = McpState::shared(&self.server);
        let data = serde_json::from_value(serde_json::json!({
            "model":call.model,"call_type":"aresponses","litellm_call_id":(area.id)().to_string(),"stream":request.stream
        }))?;
        let log = state(&self.server, &data, (area.now)(), area.id)?;
        Ok(Dispatched::new(nested, log).execute(request).await?)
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
impl Provider {
    // B955 reads presence from metadata. The key itself, including its non-serializable access markers, stays on the ports.
    pub(super) fn admitted(
        &self,
        call: &ResponsesCreateCall,
        gateway: &dyn CreateInterception<()>,
    ) -> Result<Option<ResponsesCreateCall>, serde_json::Error> {
        let tools = call.tools.as_deref().unwrap_or_default();
        if !tools
            .iter()
            .any(|tool| gateway.mcp_requested(Some(&[value_from_prompt(&tool.0)])))
        {
            return Ok(None);
        }
        let mut copy = call.clone();
        copy.kwargs.shift_remove("user_api_key_auth");
        let key: PrincipalFacts = serde_json::from_value(serde_json::to_value(&self.auth)?)?;
        let identity = [
            ("project_id", key.project_id.as_deref()),
            ("project_alias", key.project_alias.as_deref()),
            ("key_alias", key.key_alias.as_deref()),
            ("api_key", logged_api_key(&key)),
            ("user_id", key.user_id.as_deref()),
            ("team_id", key.team_id.as_deref()),
            ("end_user_id", key.end_user_id.as_deref()),
            ("org_id", key.org_id.as_deref()),
            ("agent_id", key.agent_id.as_deref()),
        ]
        .into_iter()
        .filter_map(|(name, id)| Some((name.to_owned(), JsonValue::Text(id?.to_owned()))))
        .collect();
        let bucket = copy
            .kwargs
            .entry("litellm_metadata".to_owned())
            .or_insert_with(|| JsonValue::Object(ParameterMap::new()));
        if let JsonValue::Object(fields) = bucket {
            fields.insert("user_api_key_auth".to_owned(), JsonValue::Object(identity));
        }
        Ok(Some(copy))
    }
    pub(super) async fn interception(&self, denied: Denied) -> impl CreateInterception<()> {
        let area = McpState::shared(&self.server);
        let mut ports: McpLlmTools = McpLlmTools::from_state(&self.server);
        ports.denied = Some(denied);
        ports.snapshot(&area).await;
        ports.key = Some(Arc::new(self.auth.clone()));
        let timeout = self.deployment.timeout;
        let limits = ApiLimits::default();
        let execution = OwnedMcpExecute {
            port: Arc::new(ports.clone()),
            logging: Arc::new(ports.clone()),
            settings: ports.execution,
            limits,
            prefixes: area.core.registry.prefixes.clone(),
            timeout,
        };
        let id = area.id;
        let now = area.now;
        DispatchInterception {
            create: self.clone(),
            search: None::<(NoFileSearch, NoFileSearch)>,
            discovery: ResponsesMcpDiscovery::new(
                ports.clone(),
                ports.clone(),
                ports.clone(),
                ports.settings.clone(),
                limits,
            ),
            executor: Arc::new(execution),
            provider: Arc::new(self.clone()),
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
            timeout,
            toolsets: ports,
        }
    }
}
