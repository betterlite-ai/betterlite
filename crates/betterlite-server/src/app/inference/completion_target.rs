pub mod targets;
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use betterlite_config::sections::openai_credentials::Settings as Credentials;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::operation::chat::ChatCall;
use betterlite_models::resolution::{CatalogTables, ResolutionError};
use betterlite_openai::chat::MockSettings;
use betterlite_openai::chat::deployment::{ChatDeployment, DeploymentError, OpenAiDefaults};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::stream::SseError;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::target::CallTarget as _;
use betterlite_sdk::completion_call::bridge_facts::ModelBridgeFacts;
use betterlite_sdk::completion_call::error::{CompletionCallError, into_call_error};
use betterlite_sdk::completion_call::ports::NoFoundryRules;
use betterlite_sdk::completion_call::target::CompletionTarget;
use betterlite_sdk::completion_call::target_async::AsyncCompletionTarget;
use betterlite_sdk::completion_request::error::CompletionRequestError;
use betterlite_sdk::completion_request::ports::{ModelMetadata as _, ProviderLookup};
use betterlite_server_ops::policy_catalog_routes::sdk::SdkSuggestModel;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::{Deadline, Runtime};
use betterlite_server_ops::policy_catalog_routes::sdk::target::{TargetSpec, build};
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysError, SysRng};
use thiserror::Error;

use crate::app::mcp::llm_tools::McpLlmTools;
use crate::routes::chat::streaming::ChatCalls;
use crate::server::error::ChatCallsError;
use crate::state::ServerState;
use betterlite_models::decisions::Json;

#[derive(Debug, Error)]
pub(crate) enum SetupError {
    #[error("provider initialization failed")]
    Transport(#[from] Box<ChatCallsError>),
    #[error("could not initialize the random source")]
    Random(#[from] SysError),
}

#[derive(Debug, Error)]
pub(crate) enum CompletionError {
    #[error("the usage chat client is unavailable")]
    Setup(#[from] Arc<SetupError>),
    #[error("could not initialize redaction")]
    Redaction(#[from] RedactionError),
    #[error("the requested model could not be resolved")]
    Resolve(#[from] ResolutionError),
    #[error("the provider could not be configured")]
    Deployment(#[from] DeploymentError),
    #[error("the SDK completion failed")]
    Call(#[from] Box<CallError>),
    #[error("invalid usage chat completion data")]
    Json(#[from] serde_json::Error),
    #[error("invalid provider stream")]
    Event(#[from] SseError),
    #[error("the model returned an unexpected completion")]
    Unexpected,
}

impl CompletionError {
    fn into_resolution(self) -> Result<ResolutionError, Self> {
        match self {
            Self::Resolve(source) | Self::Deployment(DeploymentError::Resolution { source }) => {
                Ok(source)
            }
            other @ (Self::Setup(_)
            | Self::Redaction(_)
            | Self::Call(_)
            | Self::Json(_)
            | Self::Event(_)
            | Self::Unexpected
            | Self::Deployment(
                DeploymentError::ApiBase { .. }
                | DeploymentError::ConfiguredBase { .. }
                | DeploymentError::Timeout { .. },
            )) => Err(other),
        }
    }
}

impl From<CompletionError> for CallError {
    fn from(error: CompletionError) -> Self {
        Self::from(plain_error(&error.to_string()))
    }
}

pub(crate) struct Client {
    mcp: McpLlmTools<Json>,
    pub(crate) calls: Arc<ChatCalls>,
    pub(crate) metadata: SdkSuggestModel,
    tables: CatalogTables,
    credentials: Credentials,
    defaults: OpenAiDefaults,
    runtime: Arc<Runtime>,
    redactor: Redactor,
}

impl Client {
    pub(crate) fn from_server(state: &ServerState) -> Result<Self, SetupError> {
        let executor = direct_executor(&state.executor)?;
        let calls = ChatCalls::new(&state.config, Arc::new(executor), state).map_err(Box::new)?;
        Ok(Self::over_calls(state, Arc::new(calls)))
    }

    // the router's chat target dispatches through the process's one ChatCalls, which holds the startup deployments
    pub(crate) fn over_calls(state: &ServerState, calls: Arc<ChatCalls>) -> Self {
        let credentials = state.config.sections.openai_credentials.clone();
        let settings = &state.config.sections.resource_sdk_settings;
        let defaults = OpenAiDefaults {
            api_bases: vec![credentials.api_base.clone()],
            api_keys: settings.openai_api_key.iter().cloned().collect(),
            organization: credentials.organization.clone(),
            request_timeout: state.config.litellm_settings.request_timeout,
            global_drop_params: state.config.sections.drop_params.policy.global_drop_params,
        };
        let metadata = SdkSuggestModel::new(
            state.shared.client.clone(),
            state.shared.environment.clone(),
        );
        Self {
            calls,
            mcp: McpLlmTools::from_state(state),
            metadata,
            tables: CatalogTables::new(Arc::clone(&state.shared.model_cost)),
            credentials,
            defaults,
            runtime: Arc::new(Runtime {
                start: Instant::now(),
            }),
            redactor: Redactor::clone(&state.redactor),
        }
    }

    pub(super) fn for_tools(
        client: &Arc<Self>,
        request: &RequestMap,
        caller: Option<&betterlite_auth::resolved_key::auth::UserAPIKeyAuth>,
    ) -> Result<Arc<Self>, CallError> {
        let (Some(key), Some(Json::List(tools))) = (caller, request.get("tools")) else {
            return Ok(Arc::clone(client));
        };
        if !tools.iter().any(|tool| matches!(tool, Json::Object(fields) if matches!(fields.get("type"), Some(Json::Text(name)) if name == "mcp"))) {
            return Ok(Arc::clone(client));
        }
        let area = client
            .mcp
            .area()
            .map_err(|error| plain_error(&error.to_string()))?;
        let state = area
            .server
            .upgrade()
            .ok_or_else(|| plain_error("MCP server unavailable"))?;
        let mut scoped = Self::over_calls(&state, Arc::clone(&client.calls));
        scoped.mcp.key = Some(Arc::new(key.clone()));
        Ok(Arc::new(scoped))
    }

    pub(crate) fn deployment_error(&self, model: &str, error: CompletionError) -> CallError {
        match error.into_resolution() {
            Ok(source) => {
                let failure =
                    CompletionCallError::Request(CompletionRequestError::Resolution(source));
                into_call_error(&failure, model, "", &self.redactor)
            }
            Err(other) => CallError::from(other),
        }
    }

    pub(crate) fn deployment(
        &self,
        lookup: &ProviderLookup<'_>,
    ) -> Result<ChatDeployment, CompletionError> {
        let resolved = self.metadata.resolve_provider(lookup)?;
        let params = LiteLlmParams {
            model: Some(lookup.model.to_owned()),
            // litellm.acompletion takes an explicit api_key over the key get_llm_provider resolves
            api_key: lookup.api_key.cloned().or(resolved.api_key),
            api_base: resolved.api_base,
            api_version: None,
            timeout: None,
            stream_timeout: None,
            max_retries: None,
            ssl_verify: None,
            rpm: None,
            tpm: None,
            weight: None,
        };
        // B5656 dispatches by the SDK's resolved name, which may have lost a provider prefix.
        let entry = ModelDeployment {
            model_name: lookup.model.to_owned(),
            model_info: ModelInfo {
                id: Some(resolved.model),
                access_groups: Vec::new(),
            },
            litellm_params: params,
        };
        let snapshot = self.tables.model_cost.load();
        Ok(ChatDeployment::resolve_with(
            &entry,
            &self.defaults,
            None,
            &self.tables.context(&snapshot),
        )?)
    }

    pub(crate) fn bridge(&self) -> ModelBridgeFacts<'_, NoFoundryRules> {
        ModelBridgeFacts {
            facts: &self.metadata,
            foundry: &NoFoundryRules,
            openai: self.credentials.clone(),
            litellm_api_base: None,
        }
    }

    pub(crate) async fn invoke(
        &self,
        model: &str,
        args: RequestMap,
        calls: Arc<dyn ChatCall>,
    ) -> Result<CallOutcome, CompletionError> {
        let lookup = ProviderLookup {
            model,
            api_base: None,
            api_key: None,
            custom_llm_provider: None,
        };
        Box::pin(self.invoke_with(&lookup, args, calls)).await
    }

    // The A2A bridge passes the agent's own api_base, api_key and provider, the kwargs litellm.acompletion takes
    pub(crate) async fn invoke_with(
        &self,
        lookup: &ProviderLookup<'_>,
        args: RequestMap,
        calls: Arc<dyn ChatCall>,
    ) -> Result<CallOutcome, CompletionError> {
        let deployment = self.deployment(lookup)?;
        let bridge = self.bridge();
        let deadline = Deadline(deployment.timeout);
        let inner = self.target(deployment, &bridge, &deadline, calls)?;
        let target = AsyncCompletionTarget {
            inner,
            callbacks: &[],
            fake_stream: self.runtime.as_ref(),
        };
        Ok(target.call(args, None).await.map_err(Box::new)?)
    }

    pub(crate) fn target<'call>(
        &'call self,
        deployment: ChatDeployment,
        bridge: &'call ModelBridgeFacts<'call, NoFoundryRules>,
        deadline: &'call Deadline,
        calls: Arc<dyn ChatCall>,
    ) -> Result<CompletionTarget<'call>, CompletionError> {
        if self.mcp.key.is_some() {
            self.mcp.timeout.get_or_init(|| deployment.timeout);
        }
        let mut target = build(TargetSpec {
            metadata: &self.metadata,
            deployment,
            bridge,
            calls,
            deadline,
            stream_bytes: self.calls.executor.client.limits.body_bytes,
        })?;
        target.mcp = &self.mcp;
        Ok(target)
    }
}

// A configured deployment can use the SDK model name as its id. Neither its mock nor its TLS overrides belong on the direct call.
fn direct_executor(server: &ChatExecutor) -> Result<ChatExecutor, SetupError> {
    let mut client = server.client.clone();
    client.deployments = Arc::new(BTreeMap::new());
    Ok(ChatExecutor {
        client,
        deployments: Vec::new(),
        mock: MockSettings::default(),
        mock_chat: server.mock_chat,
        mock_embedding: server.mock_embedding,
        vertex_dispatch_settings: server.vertex_dispatch_settings.clone(),
        vertex_chat: server.vertex_chat.as_ref().map(Arc::clone),
        model_cost: Arc::clone(&server.model_cost),
        catalog: server.catalog.clone(),
        random: Mutex::new(StdRng::try_from_rng(&mut SysRng)?),
        clock: server.clock,
        next_id: server.next_id,
        redactor: Redactor::clone(&server.redactor),
    })
}
