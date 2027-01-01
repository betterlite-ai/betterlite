pub(crate) mod headers;

use std::sync::{Arc, PoisonError, Weak};

use async_trait::async_trait;
use betterlite_config::sections::mock_response::selection::{MockPermission, resolve_mock};
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::extra_body::{
    ProviderSpecificRequest, add_provider_specific_params,
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::mock::chat::answer;
use betterlite_logging::logging_pre_post::args::{AdditionalArgs, RawBody};
use betterlite_logging::logging_pre_post::masking::mask_extra_fields;
use betterlite_logging::logging_pre_post::pre_call::{PreCall, pre_call};
use betterlite_logging::spend_sanitize::REDACTED_BY_LITELM;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::client_mock;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_openai::codestral_records::options::SUPPORTED_PARAMS as FIM_PARAMS;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::text_completion_execution::request::accepts;
use betterlite_openai::text_completion_policy::SUPPORTED_PARAMS;
use betterlite_openai::text_completion_request::{
    CUSTOM_PROMPT_PARAMS, extra_body::EXTRA_BODY_PARAMS,
};
use betterlite_openai::text_completion_transport::call::validate_environment;
use betterlite_provider::provider::Provider;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_server_management::health_probe_modes::calls::{HealthProbeReply, ProbeCall};
use betterlite_server_management::health_probe_modes::error::HealthProbeError;
use betterlite_server_ops::health_native_backend::seams::{
    EmbeddingProbeCall, TextCompletionProbeCall,
};
use secrecy::ExposeSecret as _;

use crate::api::responses_read_routes::processor::ServerProcessor;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::default_keys::{AttemptCall, attempt_deployment};
use crate::app::inference::router_calls::text_executors::{
    Answer, COMPLETION, CREDENTIALS, EMBEDDING, ProviderCall, intake_fields,
};
use crate::app::inference::router_completion::RouterPortError;
use crate::app::inference::router_completion::chat_target::ChatTarget;
use crate::app::inference::shadow_eval::sdk_call::direct_target;
use crate::routes::chat::provider_fields::provider_body;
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
    async fn embed(&self, call: ProbeCall) -> Result<HealthProbeReply, HealthProbeError> {
        let explicit_key = call
            .api_key
            .as_ref()
            .is_some_and(|key| !key.expose_secret().is_empty());
        let (mut request, row) = self
            .prepare(EMBEDDING, call, AttemptCall::Embedding)
            .await?;
        // Settings::direct reads only presence. Dispatch takes the credential from the typed row.
        if explicit_key {
            request.args.insert(
                "api_key".to_owned(),
                Json::Text(REDACTED_BY_LITELM.to_owned()),
            );
        }
        let mut provider = self.provider_call(&request, row)?;
        record_request(&provider, "input", None)?;
        probe_reply(Box::pin(provider.embed()).await)
    }
}

#[async_trait]
impl TextCompletionProbeCall for DirectProbes {
    async fn complete(&self, call: ProbeCall) -> Result<HealthProbeReply, HealthProbeError> {
        let execution = &self.target.client.calls.completion;
        let kind = AttemptCall::TextCompletion { execution };
        let (request, row) = self.prepare(COMPLETION, call, kind).await?;
        let mut provider = self.provider_call(&request, row)?;
        if let Some(mock) = completion_mock(&provider)? {
            return Ok(mock);
        }
        provider.fields = completion_fields(provider.fields, &provider.row)?;
        // A diagnostic needs the authorization header's name but never its credential.
        let mut headers = validate_environment(None);
        if provider.row.api_key.is_some() {
            headers
                .0
                .insert("Authorization".to_owned(), "<redacted>".to_owned());
        }
        let shown = transcode(&headers.0).map_err(unclassified)?;
        record_request(&provider, "prompt", Some(shown))?;
        probe_reply(headers::complete(provider).await)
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
            Arc::make_mut(&mut target.rows)
                .defaults
                .api_keys
                .insert(0, key.clone());
        }
        let (ready, args) = attempt_deployment(&target, parameters, kind)
            .await
            .map_err(unclassified)?;
        let mut row = ready.pick(&args).map_err(unclassified)?;
        if call.api_key.is_some() {
            row.api_key = call.api_key;
        }
        let logging = call
            .logging
            .and_then(|log| log.logging_state())
            .map(|state| LoggingHandle {
                state,
                correlation: Arc::default(),
                deferred: Arc::default(),
            });
        let request = GenericRequest {
            call_type: operation.to_owned(),
            args,
            logging,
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
        data.remove("deployment_id");
        data.remove("azure");
        for credential in CREDENTIALS.split_whitespace() {
            data.remove(credential);
        }
        let accepted = CUSTOM_PROMPT_PARAMS.into_iter().chain([
            "base_model",
            "provider_specific_header",
            "provider_affinity_header",
            "session_id",
            "litellm_session_id",
        ]);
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

fn completion_mock(
    provider: &ProviderCall<'_>,
) -> Result<Option<HealthProbeReply>, HealthProbeError> {
    if !provider.data.contains_key("mock_response")
        && !provider.data.contains_key("mock_tool_calls")
    {
        return Ok(None);
    }
    // These are operator-supplied health_check_params.
    let permission = MockPermission {
        allow_client_mock_response: true,
    };
    let fields = transcode(&provider.data).map_err(unclassified)?;
    let (response, tools) = client_mock(&fields, permission).map_err(unclassified)?;
    let n = transcode(&provider.data.get("n")).map_err(unclassified)?;
    let Some(plan) = resolve_mock(response.as_ref(), None, tools.as_deref(), n) else {
        return Ok(None);
    };
    match answer(&plan) {
        Ok(_) => Ok(Some(HealthProbeReply::default())),
        Err(error) => {
            let failure =
                provider.provider_error(error.status().unwrap_or(500), &error.to_string());
            probe_reply(Err(failure)).map(Some)
        }
    }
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
fn completion_fields(fields: Object, row: &ChatDeployment) -> Result<Object, HealthProbeError> {
    let params: Params = transcode(&fields).map_err(unclassified)?;
    let (standard, extensions): (Params, Params) = params.into_iter().partition(|(name, _)| {
        let key = name.as_str();
        matches!(
            key,
            "prompt" | "mock_response" | "api_version" | "mock_tool_calls" | "ttl"
        ) || accepts(key)
            || SUPPORTED_PARAMS.contains(&key)
            || FIM_PARAMS.contains(&key)
            || EXTRA_BODY_PARAMS.contains(&key)
            || CUSTOM_PROMPT_PARAMS.contains(&key)
    });
    if extensions.is_empty() {
        return Ok(fields);
    }
    let options = ProviderSpecificRequest {
        passed_params: &extensions,
        custom_llm_provider: Provider::slug(row),
        openai_params: &[],
        additional_drop_params: &row.drop_policy.additional_drop_params,
    };
    let merged = add_provider_specific_params(standard, &options).map_err(unclassified)?;
    transcode(&merged).map_err(unclassified)
}

fn record_request(
    call: &ProviderCall<'_>,
    input: &str,
    headers: Option<JsonObject>,
) -> Result<(), HealthProbeError> {
    let Some(log) = &call.request.logging else {
        return Ok(());
    };
    let mut body: JsonObject = transcode(&call.fields).map_err(unclassified)?;
    body.shift_remove("headers");
    body.shift_remove("extra_headers");
    let model = match &call.row.provider {
        DeploymentProvider::OpenAi { model } | DeploymentProvider::Unsupported { model } => model,
    };
    body.insert("model".to_owned(), Json::Text(model.clone()));
    mask_extra_fields(&mut body, call.fields.keys()).map_err(unclassified)?;
    let event = PreCall {
        input: body.get(input).cloned().unwrap_or(Json::Null),
        model: Some(model.clone()),
        additional_args: AdditionalArgs {
            api_base: Some(call.row.api_base.clone()),
            headers,
            complete_input_dict: Some(RawBody::Object(body)),
            request_str: None,
            openai_sdk: None,
            passthrough: JsonObject::new(),
        },
    };
    let env = ServerProcessor::env(&call.server.redactor);
    let mut state = log.state.lock().unwrap_or_else(PoisonError::into_inner);
    pre_call(&mut state, &event, &env).map_err(unclassified)?;
    Ok(())
}
