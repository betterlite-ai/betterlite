use super::failure::report_headers;
use crate::api::request_intake::apply_edge_overrides;
use crate::app::inference::completion_target::Client;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::shadow_eval::shadow_routers;
use crate::app::mcp::state::McpState;
use crate::server::chat_setup::entry::RowInputs;
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::api::request_intake::input::RequestIntakeResult;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::{Operation, chat::ChatFailure};
use betterlite_error::dispatch::{DispatchInput, RawException, RawExceptionBody, dispatch};
use betterlite_error::parse::extract_facts;
use betterlite_logging::logging_failure::{FailureReport, FailureTiming};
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
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::completion_call::error::{CompletionCallError, into_call_error};
use betterlite_sdk::completion_call::request::{
    chat_body, chat_operation, dispatch_model_id, execute,
};
use betterlite_sdk::completion_request::{call::PreparedCompletion, prepare_acompletion};
use betterlite_server_mcp::mcp::sampling_handler::ports::SamplingCallError::{self, Failed};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Deadline;
use secrecy::SecretString;
use serde_json::Number;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

// The shared router chooses a deployment on each attempt. Only the transport overrides belong to this caller.
pub(super) struct Services {
    client: Client,
    rows: RowInputs,
}

pub(super) struct Target {
    pub(super) state: Arc<ServerState>,
    pub(super) services: Arc<Services>,
    pub(super) clock: Arc<dyn WrapperClock>,
    pub(super) key: Option<SecretString>,
    pub(super) intake: RequestIntakeResult,
}
impl Target {
    pub(super) fn pick(&self, request: &RequestMap) -> Result<ChatDeployment, CallError> {
        let id = dispatch_model_id(request, "");
        let rows = &self.state.executor.deployments;
        let selected = match rows.iter().find(|row| row.model_id == id) {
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

    async fn send(
        &self,
        request: &RequestMap,
        deployment: ChatDeployment,
    ) -> Result<CallOutcome, CompletionCallError> {
        let client = &self.services.client;
        let deadline = Deadline(deployment.timeout);
        let bridge = client.bridge();
        let calls = Arc::clone(&client.calls);
        let built = client.target(deployment, &bridge, &deadline, calls);
        let target = built.map_err(CallError::from)?;
        let args = serde_json::from_value(serde_json::to_value(request)?)?;
        let prepared =
            Box::pin(prepare_acompletion(&args, &target.settings, &target.ports)).await?;
        let PreparedCompletion::Dispatch(call) = prepared else {
            return Ok(target.call(request.clone(), None).await?);
        };
        let mut operation =
            chat_operation(&call, &chat_body(&call)?, target.calls, target.ids.as_ref())?;
        if let Operation::Chat(chat) = &mut operation {
            // Leave provider model IDs intact. Only the public chat response uses the caller's alias.
            chat.request.model = None;
            if !call.headers.is_empty() {
                let headers = serde_json::to_value(&call.headers)?;
                let fields = &mut chat.request.passthrough;
                fields.insert("headers".to_owned(), headers);
            }
        }
        let limit = target.stream_bytes;
        execute(&target.dispatch, operation, call.timeout.as_ref(), limit).await
    }

    fn classify(&self, error: &CompletionCallError, model: &str, provider: String) -> CallError {
        let redactor = &self.state.redactor;
        let mut mapped = into_call_error(error, model, &provider, redactor);
        let CompletionCallError::Dispatch(DispatchError::Chat {
            source: ChatFailure::Route(ChatError::Provider { response }),
        }) = error
        else {
            return mapped;
        };
        let status_code = Some(response.status);
        let body = serde_json::from_slice::<RawExceptionBody>(&response.body).ok();
        let message = extract_facts(&response.body, status_code).message;
        let mut error_str = message.unwrap_or_else(|| error.to_string());
        if let Some(fields) = &body {
            let flat = [&fields.kind, &fields.code];
            let detail = fields.error.as_ref();
            let markers = detail.map_or(flat, |nested| [&nested.kind, &nested.code]);
            for marker in markers.into_iter().flatten() {
                error_str.push(' ');
                error_str.push_str(marker);
            }
        }
        let raw = RawException {
            model: model.to_owned(),
            custom_llm_provider: provider,
            error_str,
            message: None,
            status_code,
            status_code_is_synthesized: false,
            body,
            exception_type: String::new(),
        };
        mapped.class = dispatch(&DispatchInput::Raw(Box::new(raw)), redactor);
        mapped
    }

    fn update_log(
        &self,
        handle: &LoggingHandle,
        model: String,
        request: &RequestMap,
        failure: Option<(FailureTiming, Duration)>,
    ) -> Result<(), CallError> {
        let mut env = setup_environment(model, request);
        let params = &mut env.litellm_params;
        for name in ["model_info", "api_base"] {
            if let Some(value) = request.get(name) {
                params.insert(name.to_owned(), value.clone());
            }
        }
        let mut state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((timing, timeout)) = failure {
            state.start_time = timing.start_time;
            let caller = self.intake.backend.client_side_timeout;
            params.insert("client_side_timeout".to_owned(), Json::Bool(caller));
            let seconds = Number::from_f64(timeout.as_secs_f64())
                .ok_or_else(|| field_error("timeout", "a number"))?;
            params.insert("timeout".to_owned(), Json::Number(seconds));
        }
        update_environment_variables(&mut state, params, env.update)
            .map_err(|error| CallError::from(plain_error(&error.to_string())))
    }

    async fn log_failure(
        &self,
        log: &LoggingHandle,
        error: &CallError,
        timing: FailureTiming,
    ) -> Result<(), CallError> {
        let class = &error.class;
        let mut facts = failure_facts(class_name(class), error.to_string(), class_status(class));
        facts.response_headers = error.response_headers.as_deref().map(report_headers);
        let report = FailureReport {
            exception: Arc::new(facts),
            traceback: String::new(),
            start_time: Some(timing.start_time),
            end_time: Some(timing.end_time),
        };
        FailureExit::for_server(&self.state)
            .map_err(|setup| CallError::from(plain_error(&setup.to_string())))?
            .log_call(&log.state, report)
            .await;
        Ok(())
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
        let timeout = deployment.timeout;
        if let Some(headers) = &self.intake.backend.headers {
            let forwarded = headers
                .iter()
                .map(|(name, value)| (name.clone(), Json::Text(value.expose().to_owned())));
            request.insert("headers".to_owned(), Json::Object(forwarded.collect()));
        }
        let start_time = self.clock.now();
        let sent = Box::pin(self.send(&request, deployment)).await;
        let timing = FailureTiming {
            start_time,
            end_time: self.clock.now(),
        };
        let result = sent.map_err(|error| self.classify(&error, &model, provider));
        // A deployment may have supplied its own credentials while the router was choosing this row.
        request.retain(|name, _| !matches!(name.as_str(), "api_key" | "headers" | "extra_headers"));
        if let Err(failure) = &result {
            let routers =
                shadow_routers(&self.state).map_err(|err| plain_error(&err.to_string()))?;
            let failed = routers
                .logging
                .start(&request)
                .map_err(|err| plain_error(&err.to_string()))?;
            self.update_log(&failed, model, &request, Some((timing, timeout)))?;
            self.log_failure(&failed, failure, timing).await?;
            return result;
        }
        if let Some(current) = logging {
            self.update_log(current, model, &request, None)?;
        }
        result
    }

    async fn retry(&self, request: RequestMap, logging: Option<&LoggingHandle>) -> Outcome {
        self.call(request, logging).await
    }
}
impl Services {
    pub(super) async fn shared(state: &Arc<ServerState>) -> Result<Arc<Self>, SamplingCallError> {
        let mcp = McpState::shared(state);
        let runtime = mcp.upstream.as_ref();
        let upstream = runtime.map_err(|err| Failed(err.to_string()))?;
        let cache = &upstream.lifecycle.transport;
        let init = || async {
            let calls = state.chat_calls().map_err(|err| Failed(err.to_string()))?;
            let env = state.shared.environment.clone();
            let costs = Arc::clone(&state.executor.model_cost);
            let azure = Arc::clone(&state.azure_runtime.composition);
            Ok::<_, SamplingCallError>(Arc::new(Self {
                client: Client::over_calls(state, calls),
                rows: RowInputs::new(&state.config, env, costs, azure),
            }))
        };
        let shared = cache.get_or_try_init(init).await?;
        Ok(Arc::clone(shared))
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
            let Json::Number(value) = request.get(name)? else {
                return None;
            };
            value.as_f64()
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
