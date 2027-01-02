pub(crate) mod diagnostics;

use std::sync::{Arc, PoisonError, Weak};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::mock_response::selection::{MockPermission, resolve_mock};
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::extra_body::{
    ProviderSpecificRequest, add_provider_specific_params,
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::mock::chat::answer;
use betterlite_core::mock::timeout::{TimeoutValue, timeout_duration};
use betterlite_logging::spend_sanitize::REDACTED_BY_LITELM;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_openai::chat::{client_mock, deployment::ChatDeployment};
use betterlite_openai::codestral_records::options::SUPPORTED_PARAMS as FIM_PARAMS;
use betterlite_openai::completion_chat_bridge::CompletionEndpoint;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::text_completion_execution::request::accepts;
use betterlite_openai::text_completion_policy::SUPPORTED_PARAMS;
use betterlite_openai::text_completion_request::{
    CUSTOM_PROMPT_PARAMS, extra_body::EXTRA_BODY_PARAMS,
};
use betterlite_provider::provider::Provider;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::{GenericRequest, error::GenericError};
use betterlite_server_management::health_probe_modes::calls::{HealthProbeReply, ProbeCall};
use betterlite_server_management::health_probe_modes::error::HealthProbeError;
use betterlite_server_ops::health_native_backend::seams::{
    EmbeddingProbeCall, TextCompletionProbeCall,
};
use opentelemetry::context::FutureExt as _;
use secrecy::ExposeSecret as _;
use tokio::time::sleep;

use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::default_keys::{AttemptCall, attempt_deployment};
use crate::app::inference::router_calls::text_executors::{
    Answer, COMPLETION, CREDENTIALS, EMBEDDING, ProviderCall, intake_fields,
};
use crate::app::inference::router_completion::{RouterPortError, chat_target::ChatTarget};
use crate::app::inference::shadow_eval::sdk_call::direct_target;
use crate::routes::chat::provider_fields::provider_body;
use crate::server::chat_setup::entry::RowInputs;
use crate::state::ServerState;
use crate::state::health::native::{reply, unclassified};

pub(crate) struct DirectProbes {
    server: Weak<ServerState>,
    target: ChatTarget,
}

#[derive(Debug, thiserror::Error)]
#[error("the health probe's server has stopped")]
struct Stopped;

#[async_trait]
impl EmbeddingProbeCall for DirectProbes {
    async fn embed(&self, mut call: ProbeCall) -> Result<HealthProbeReply, HealthProbeError> {
        // Embedding resolves the original model before selecting Azure and ignores completion's deployment_id.
        let params = &mut call.parameters;
        params.shift_remove("deployment_id");
        if matches!(params.get("azure"), Some(Json::Bool(true)))
            && let Some(model) = text(params, "model")
        {
            let original = ResolutionRequest {
                model,
                custom_llm_provider: text(params, "custom_llm_provider"),
                api_base: text(params, "api_base"),
                api_key: call.api_key.as_ref(),
            };
            let found =
                RowInputs::with_context(&self.target.rows, |context| resolve(&original, context))
                    .map_err(unclassified)?;
            params.insert("model".to_owned(), Json::Text(found.model));
        }
        let key = call.api_key.as_ref();
        let explicit_key = key.is_some_and(|value| !value.expose_secret().is_empty());
        let kind = AttemptCall::Embedding;
        let (mut request, row) = self.prepare(EMBEDDING, call, kind).await?;
        // Settings::direct reads only presence. Dispatch takes the credential from the typed row.
        if explicit_key {
            let marker = Json::Text(REDACTED_BY_LITELM.to_owned());
            request.args.insert("api_key".to_owned(), marker);
        }
        let mut provider = self.provider_call(&request, row)?;
        let context = diagnostics::context(request.logging.as_ref(), Some(&provider.row.api_base));
        probe_reply(Box::pin(provider.embed()).with_context(context).await)
    }
}

#[async_trait]
impl TextCompletionProbeCall for DirectProbes {
    async fn complete(&self, call: ProbeCall) -> Result<HealthProbeReply, HealthProbeError> {
        let execution = &self.target.client.calls.completion;
        let kind = AttemptCall::TextCompletion { execution };
        let (request, row) = self.prepare(COMPLETION, call, kind).await?;
        let mut provider = self.provider_call(&request, row)?;
        if matches!(request.args.get("mock_timeout"), Some(Json::Bool(true))) {
            let global = self.target.rows.defaults.request_timeout;
            sleep(mock_delay(&provider.data, global)?).await;
            let error = provider.provider_error(408, "This is a mock timeout error");
            return probe_reply(Err(error));
        }
        if let Some(mock) = completion_mock(&provider)? {
            return Ok(mock);
        }
        let endpoint = execution.endpoint(&provider.row);
        provider.fields = completion_fields(&provider.fields, &provider.row, endpoint)?;
        let slot = diagnostics::ChatHeaders::default();
        let context = diagnostics::context(request.logging.as_ref(), Some(&provider.row.api_base))
            .with_value(slot.clone());
        // An empty SDK option must not change the bridge's choice of model policy.
        provider.fields.retain(|key, value| {
            key != "extra_body" || value.as_object().is_none_or(|body| !body.is_empty())
        });
        let mut result = Box::pin(provider.complete()).with_context(context).await;
        let captured = slot.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let (Ok((_, hidden)), Some(headers)) = (&mut result, captured) {
            hidden.insert("headers".to_owned(), headers);
        }
        probe_reply(result)
    }
}

impl DirectProbes {
    pub(crate) fn new(server: &Arc<ServerState>) -> Result<Self, RouterPortError> {
        let calls = server.chat_calls().map_err(RouterPortError::Calls)?;
        Ok(Self {
            server: Arc::downgrade(server),
            target: direct_target(server, calls),
        })
    }

    async fn prepare(
        &self,
        operation: &str,
        call: ProbeCall,
        kind: AttemptCall<'_>,
    ) -> Result<(GenericRequest, ChatDeployment), HealthProbeError> {
        let mut parameters = call.parameters;
        parameters.shift_remove("model_info");
        let mut target = self.target.clone();
        if let Some(key) = &call.api_key {
            let defaults = &mut Arc::make_mut(&mut target.rows).defaults;
            defaults.api_keys.insert(0, key.clone());
        }
        let (ready, args) = attempt_deployment(&target, parameters, kind)
            .await
            .map_err(unclassified)?;
        let mut row = ready.pick(&args).map_err(unclassified)?;
        row.api_key = call.api_key.or(row.api_key);
        let request = GenericRequest {
            call_type: operation.to_owned(),
            args,
            logging: call.logging.and_then(|log| {
                Some(LoggingHandle {
                    state: log.logging_state()?,
                    correlation: Arc::default(),
                    deferred: Arc::default(),
                })
            }),
            caller: None,
        };
        Ok((request, row))
    }

    // Go straight to the route's single-deployment Dispatch. Router attempts also run failure callbacks.
    fn provider_call<'call>(
        &self,
        request: &'call GenericRequest,
        row: ChatDeployment,
    ) -> Result<ProviderCall<'call>, HealthProbeError> {
        let server = self.server.upgrade().ok_or_else(|| unclassified(Stopped))?;
        let source = transcode(&request.args).map_err(unclassified)?;
        let mut data = intake_fields(&source, &request.call_type);
        let credentials = CREDENTIALS.split_whitespace();
        for key in credentials.chain(["deployment_id", "azure"]) {
            data.remove(key);
        }
        let options = "base_model provider_specific_header provider_affinity_header session_id litellm_session_id";
        let accepted = CUSTOM_PROMPT_PARAMS
            .into_iter()
            .chain(options.split_whitespace());
        let fields = provider_body(&Object::new(), &data, accepted);
        Ok(ProviderCall {
            server,
            request,
            row,
            fields,
            data,
            intake: None,
        })
    }
}

pub(super) fn mock_delay(data: &Object, global: Option<f64>) -> Result<Duration, HealthProbeError> {
    let timeout = ["timeout", "request_timeout"]
        .into_iter()
        .find_map(|name| data.get(name).filter(|value| !value.is_null()))
        .map(transcode)
        .transpose()
        .map_err(unclassified)?
        .unwrap_or_else(|| TimeoutValue::Seconds(global.unwrap_or(600.0_f64)));
    timeout_duration(&timeout).map_err(unclassified)
}

fn completion_mock(call: &ProviderCall<'_>) -> Result<Option<HealthProbeReply>, HealthProbeError> {
    if !call.data.contains_key("mock_response") && !call.data.contains_key("mock_tool_calls") {
        return Ok(None);
    }
    let permission = MockPermission {
        allow_client_mock_response: true,
    };
    let fields = transcode(&call.data).map_err(unclassified)?;
    let (response, tools) = client_mock(&fields, permission).map_err(unclassified)?;
    let choices = transcode(&call.data.get("n")).map_err(unclassified)?;
    let Some(plan) = resolve_mock(response.as_ref(), None, tools.as_deref(), choices) else {
        return Ok(None);
    };
    if let Err(error) = answer(&plan) {
        let failure = call.provider_error(error.status().unwrap_or(500), &error.to_string());
        return probe_reply(Err(failure)).map(Some);
    }
    Ok(Some(HealthProbeReply::default()))
}

pub(super) fn probe_reply(
    result: Result<Answer, GenericError>,
) -> Result<HealthProbeReply, HealthProbeError> {
    let (_, hidden) = result.map_err(|source| HealthProbeError::Backend {
        class: source.class(),
        message: source.to_string(),
        source: Box::new(source),
    })?;
    Ok(reply(Some(&Json::Object(hidden))))
}

// A direct SDK call accepts provider extensions that the HTTP completion parser expects under extra_body.
fn completion_fields(
    fields: &Object,
    row: &ChatDeployment,
    endpoint: CompletionEndpoint,
) -> Result<Object, HealthProbeError> {
    let params: Params = transcode(fields).map_err(unclassified)?;
    let provider = Provider::slug(row);
    let bridge = endpoint == CompletionEndpoint::Chat && matches!(provider, "openai" | "azure");
    let (standard, extensions): (Params, Params) = params.into_iter().partition(|(name, _)| {
        let key = name.as_str();
        // Text-only options reach a chat model through the same provider extension merger.
        if matches!(key, "best_of" | "echo" | "suffix") || EXTRA_BODY_PARAMS.contains(&key) {
            return !bridge;
        }
        key != "extra_body"
            && (matches!(
                key,
                "prompt" | "mock_response" | "api_version" | "mock_tool_calls" | "ttl"
            ) || accepts(key)
                || SUPPORTED_PARAMS.contains(&key)
                || FIM_PARAMS.contains(&key)
                || CUSTOM_PROMPT_PARAMS.contains(&key))
    });
    let options = ProviderSpecificRequest {
        passed_params: &extensions,
        custom_llm_provider: provider,
        openai_params: &[],
        additional_drop_params: &row.drop_policy.additional_drop_params,
    };
    let merged = add_provider_specific_params(standard, &options).map_err(unclassified)?;
    transcode(&merged).map_err(unclassified)
}
