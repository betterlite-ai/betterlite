use std::mem;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::api::request_intake::input::RequestIntakeResult;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::{Operation, chat::ChatFailure};
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::parse::extract_facts;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::logging_state::updates::update_environment_variables;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{deployment::ChatDeployment, execution::ChatError};
use betterlite_provider::provider::Provider;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_setup::function_setup::environment::setup_environment;
use betterlite_sdk::call_wrapper::error::{
    CallError, class_name, class_status, field_error, plain_error,
};
use betterlite_sdk::call_wrapper::fields::{field, object_field};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::completion_call::error::{CompletionCallError, into_call_error};
use betterlite_sdk::completion_call::request::{
    chat_body, chat_operation, dispatch_model_id, execute,
};
use betterlite_sdk::completion_request::{call::PreparedCompletion, prepare_acompletion};
use betterlite_server_mcp::mcp::sampling_handler::ports::SamplingCallError;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Deadline;
use chrono::Utc;
use secrecy::SecretString;

use crate::api::request_intake::apply_edge_overrides;
use crate::app::inference::completion_target::Client;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::shadow_eval::shadow_routers;
use crate::app::mcp::state::McpState;
use crate::routes::chat::streaming::ChatCalls;
use crate::server::chat_setup::entry::RowInputs;
use crate::state::ServerState;

// The shared router chooses a deployment on each attempt. Only the transport overrides belong to this caller.
pub(super) struct Services {
    client: Client,
    rows: RowInputs,
}

pub(super) struct Target {
    state: Arc<ServerState>,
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
        let key = if let Some(Json::Text(secret)) = data.shift_remove("api_key") {
            Some(SecretString::from(secret))
        } else {
            None
        };
        data.shift_remove("headers");
        intake.secret_fields.raw_headers.clear();
        let target = Self {
            state: Arc::clone(state),
            key,
            intake,
        };
        slot.set(Arc::new(target)).map_err(|_| {
            SamplingCallError::Failed("sampling request already prepared".to_owned())
        })?;
        Ok(data)
    }

    pub(super) fn pick(&self, request: &RequestMap) -> Result<ChatDeployment, CallError> {
        let id = dispatch_model_id(request, "");
        let rows = &self.state.executor.deployments;
        let selected = match rows.iter().find(|row| row.model_id == id) {
            Some(row) => row.clone(),
            None => self.services()?.resolve(request, id)?,
        };
        let mut deployment = apply_edge_overrides(selected, &self.intake);
        if let Some(key) = &self.key {
            deployment.authorization = None;
            deployment.api_key = Some(key.clone());
        }
        Ok(deployment)
    }

    async fn send(
        &self,
        request: &RequestMap,
        deployment: ChatDeployment,
    ) -> Result<CallOutcome, CompletionCallError> {
        let services = self.services()?;
        let client = &services.client;
        let deadline = Deadline(deployment.timeout);
        let bridge = client.bridge();
        let calls = Arc::<ChatCalls>::clone(&client.calls);
        let target = client
            .target(deployment, &bridge, &deadline, calls)
            .map_err(CallError::from)?;
        let args = serde_json::from_value(serde_json::to_value(request)?)?;
        let prepared =
            Box::pin(prepare_acompletion(&args, &target.settings, &target.ports)).await?;
        let PreparedCompletion::Dispatch(mut call) = prepared else {
            return target
                .call(request.clone(), None)
                .await
                .map_err(CompletionCallError::from);
        };
        for (name, value) in self.intake.backend.headers.iter().flatten() {
            call.headers
                .insert(name.clone(), Json::Text(value.expose().to_owned()));
        }
        let mut operation =
            chat_operation(&call, &chat_body(&call)?, target.calls, target.ids.as_ref())?;
        if let Operation::Chat(chat) = &mut operation {
            // Leave provider model IDs intact. Only the public chat response uses the caller's alias.
            chat.request.model = None;
            if !call.headers.is_empty() {
                let headers = serde_json::to_value(&call.headers)?;
                chat.request
                    .passthrough
                    .insert("headers".to_owned(), headers);
            }
        }
        let limit = target.stream_bytes;
        execute(&target.dispatch, operation, call.timeout.as_ref(), limit).await
    }

    fn services(&self) -> Result<Arc<Services>, CallError> {
        let state = &self.state;
        let mcp = McpState::shared(state);
        let upstream = mcp
            .upstream
            .as_ref()
            .map_err(|error| CallError::from(plain_error(&error.to_string())))?;
        let calls = state
            .chat_calls()
            .map_err(|error| CallError::from(plain_error(&error.to_string())))?;
        Ok(Arc::clone(upstream.transport.get_or_init(|| {
            Arc::new(Services {
                client: Client::over_calls(state, calls),
                rows: RowInputs::new(
                    &state.config,
                    state.shared.environment.clone(),
                    Arc::clone(&state.executor.model_cost),
                    Arc::clone(&state.azure_runtime.composition),
                ),
            })
        })))
    }
}

type Outcome = Result<CallOutcome, CallError>;

#[async_trait]
impl CallTarget for Target {
    fn name(&self) -> &'static str {
        "acompletion"
    }

    async fn call(&self, mut request: RequestMap, logging: Option<&LoggingHandle>) -> Outcome {
        let model: String =
            field(&request, "model")?.ok_or_else(|| field_error("model", "a string"))?;
        let deployment = self.pick(&request)?;
        let provider = Provider::slug(&deployment).to_owned();
        let result = Box::pin(self.send(&request, deployment))
            .await
            .map_err(|error| {
                let redactor = &self.state.redactor;
                let mut mapped = into_call_error(&error, &model, &provider, redactor);
                if let CompletionCallError::Dispatch(DispatchError::Chat {
                    source: ChatFailure::Route(ChatError::Provider { response }),
                }) = error
                {
                    let status = response.status;
                    let status_code = Some(status);
                    let message = extract_facts(&response.body, status_code).message;
                    let detail = message.as_deref().unwrap_or_default();
                    let raw = RawException {
                        model: model.clone(),
                        custom_llm_provider: provider,
                        error_str: format!("Error code: {status} - {detail}"),
                        message,
                        status_code,
                        status_code_is_synthesized: false,
                        body: serde_json::from_slice(&response.body).ok(),
                        exception_type: String::new(),
                    };
                    mapped.class = dispatch(&DispatchInput::Raw(Box::new(raw)), redactor);
                }
                mapped
            });
        // A deployment may have supplied its own credentials while the router was choosing this row.
        for key in ["api_key", "headers", "extra_headers"] {
            request.shift_remove(key);
        }
        let failed;
        let handle = if result.is_err() {
            let routers = shadow_routers(&self.state)
                .map_err(|error| CallError::from(plain_error(&error.to_string())))?;
            failed = routers
                .logging
                .start(&request)
                .map_err(|error| CallError::from(plain_error(&error.to_string())))?;
            &failed
        } else if let Some(current) = logging {
            current
        } else {
            return result;
        };
        {
            let mut env = setup_environment(model, &request);
            for name in ["model_info", "api_base"] {
                if let Some(value) = request.get(name) {
                    env.litellm_params.insert(name.to_owned(), value.clone());
                }
            }
            let mut state = handle
                .state
                .lock()
                .map_err(|error| CallError::from(plain_error(&error.to_string())))?;
            update_environment_variables(&mut state, &env.litellm_params, env.update)
                .map_err(|error| CallError::from(plain_error(&error.to_string())))?;
        }
        if let Err(error) = &result {
            let class = &error.class;
            let facts = failure_facts(class_name(class), error.to_string(), class_status(class));
            let report = FailureReport {
                exception: Arc::new(facts),
                traceback: String::new(),
                start_time: None,
                end_time: Some(Utc::now().fixed_offset()),
            };
            FailureExit::for_server(&self.state)
                .map_err(|setup| CallError::from(plain_error(&setup.to_string())))?
                .log_call(&handle.state, report)
                .await;
        }
        result
    }

    async fn retry(&self, request: RequestMap, logging: Option<&LoggingHandle>) -> Outcome {
        self.call(request, logging).await
    }
}

impl Services {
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
