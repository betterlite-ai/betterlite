use std::mem;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::api::request_intake::input::RequestIntakeResult;
use betterlite_logging::logging_state::updates::update_environment_variables;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_setup::function_setup::environment::setup_environment;
use betterlite_sdk::call_wrapper::error::{CallError, field_error, plain_error};
use betterlite_sdk::call_wrapper::fields::{field, object_field};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::completion_call::request::dispatch_model_id;
use betterlite_sdk::router_completion::{RouterCompletion, RouterCompletionParts};
use betterlite_server_mcp::mcp::sampling_handler::ports::SamplingCallError;
use secrecy::SecretString;

use crate::api::request_intake::apply_edge_overrides;
use crate::app::inference::completion_target::Client;
use crate::app::inference::completion_target::targets::{CallKind, DeploymentPick, call_target};
use crate::app::mcp::state::McpState;
use crate::server::chat_setup::entry::RowInputs;
use crate::state::ServerState;

// The shared router chooses a deployment on each attempt. Only the transport overrides belong to this caller.
pub(super) struct Services {
    client: Client,
    rows: RowInputs,
}

pub(super) struct Target {
    services: Arc<Services>,
    key: Option<SecretString>,
    intake: RequestIntakeResult,
}

impl Target {
    pub(super) fn take(
        state: &Arc<ServerState>,
        mut intake: RequestIntakeResult,
        slot: &OnceLock<Arc<Self>>,
    ) -> Result<RequestMap, SamplingCallError> {
        let mut data = mem::take(&mut intake.data);
        data.shift_remove("secret_fields");
        let key = match data.shift_remove("api_key") {
            Some(Json::Text(value)) => Some(SecretString::from(value)),
            None | Some(Json::Null) => None,
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                return Err(SamplingCallError::Failed("invalid provider key".to_owned()));
            }
        };
        let backend = &intake.backend;
        if key.is_none() && backend.organization.is_none() && backend.timeout.is_none() {
            return Ok(data);
        }
        intake.secret_fields.raw_headers.clear();
        let target = Self {
            services: Services::shared(state)?,
            key,
            intake,
        };
        slot.set(Arc::new(target)).map_err(|_| {
            SamplingCallError::Failed("sampling request already prepared".to_owned())
        })?;
        Ok(data)
    }

    // Keep the gateway's routing, checks, cooldowns, counters and fallbacks, including for retries.
    pub(super) fn bind(self: &Arc<Self>, router: &mut RouterCompletion) {
        let parts = &router.parts;
        router.parts = Arc::new(RouterCompletionParts {
            async_target: Arc::<Self>::clone(self),
            sync_target: Arc::clone(&parts.sync_target),
            api_base: Arc::clone(&parts.api_base),
            routing: Arc::clone(&parts.routing),
            stamps: Arc::clone(&parts.stamps),
            fallbacks: Arc::clone(&parts.fallbacks),
            helpers: Arc::clone(&parts.helpers),
            streams: Arc::clone(&parts.streams),
            reasoning: Arc::clone(&parts.reasoning),
            compaction: Arc::clone(&parts.compaction),
            scheduler: Arc::clone(&parts.scheduler),
            metrics: Arc::clone(&parts.metrics),
            clients: Arc::clone(&parts.clients),
            prompts: Arc::clone(&parts.prompts),
            silent: parts.silent.clone(),
            clock: Arc::clone(&parts.clock),
            metadata: Arc::clone(&parts.metadata),
            bridge: Arc::clone(&parts.bridge),
        });
    }

    async fn dispatch(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
        kind: CallKind,
    ) -> Result<CallOutcome, CallError> {
        if let Some(handle) = logging {
            let model =
                field(&request, "model")?.ok_or_else(|| field_error("model", "a string"))?;
            let mut env = setup_environment(model, &request);
            env.litellm_params.extend(
                request
                    .iter()
                    .filter(|(name, _)| matches!(name.as_str(), "model_info" | "api_base"))
                    .map(|(name, value)| (name.clone(), value.clone())),
            );
            let mut state = handle
                .state
                .lock()
                .map_err(|_| CallError::from(plain_error("sampling log unavailable")))?;
            update_environment_variables(&mut state, &env.litellm_params, env.update)
                .map_err(|error| CallError::from(plain_error(&error.to_string())))?;
        }
        call_target(self, request, logging, kind).await
    }
}

#[async_trait]
impl CallTarget for Target {
    fn name(&self) -> &'static str {
        "acompletion"
    }

    async fn call(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.dispatch(request, logging, CallKind::AsyncCall).await
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.dispatch(request, logging, CallKind::AsyncRetry).await
    }
}

impl DeploymentPick for Target {
    fn client(&self) -> &Client {
        &self.services.client
    }

    fn pick(&self, request: &RequestMap) -> Result<ChatDeployment, CallError> {
        let id = dispatch_model_id(request, "");
        let deployments = &self.client().calls.executor.deployments;
        let selected = match deployments.iter().find(|row| row.model_id == id) {
            Some(row) => row.clone(),
            None => self.services.resolve(request, id)?,
        };
        let mut deployment = apply_edge_overrides(selected, &self.intake);
        if let Some(key) = &self.key {
            deployment.authorization = None;
            deployment.api_key = Some(key.clone());
        }
        Ok(deployment)
    }
}

impl Services {
    fn shared(state: &Arc<ServerState>) -> Result<Arc<Self>, SamplingCallError> {
        let mcp = McpState::shared(state);
        let upstream = mcp
            .upstream
            .as_ref()
            .map_err(|error| SamplingCallError::Failed(error.to_string()))?;
        let calls = state
            .chat_calls()
            .map_err(|error| SamplingCallError::Failed(error.to_string()))?;
        let services = upstream.transport.get_or_init(|| {
            Arc::new(Self {
                client: Client::over_calls(state, calls),
                rows: RowInputs::new(
                    &state.config,
                    state.shared.environment.clone(),
                    Arc::clone(&state.executor.model_cost),
                    Arc::clone(&state.azure_runtime.composition),
                ),
            })
        });
        Ok(Arc::clone(services))
    }

    // A row added after startup exists only in the live router's merged attempt arguments.
    fn resolve(&self, request: &RequestMap, id: String) -> Result<ChatDeployment, CallError> {
        let model: String =
            field(request, "model")?.ok_or_else(|| field_error("model", "a string"))?;
        let group = object_field(request, "metadata")?
            .map(|fields| field(fields, "model_group"))
            .transpose()?
            .flatten();
        let seconds = |name: &str| {
            let Json::Number(number) = request.get(name)? else {
                return None;
            };
            number.as_f64()
        };
        let deployment = ModelDeployment {
            model_name: group.unwrap_or_else(|| model.clone()),
            model_info: ModelInfo {
                id: Some(id),
                access_groups: Vec::new(),
            },
            litellm_params: LiteLlmParams {
                model: Some(model),
                api_key: field::<String>(request, "api_key")?.map(SecretString::from),
                api_base: field(request, "api_base")?,
                api_version: field(request, "api_version")?,
                ssl_verify: field(request, "ssl_verify")?,
                timeout: seconds("timeout"),
                stream_timeout: seconds("stream_timeout"),
                max_retries: None,
                rpm: None,
                tpm: None,
                weight: None,
            },
        };
        self.rows
            .resolve(&deployment, request)
            .map_err(|error| CallError::from(plain_error(&error.to_string())))
    }
}
