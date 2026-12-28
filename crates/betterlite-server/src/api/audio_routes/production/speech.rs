use std::error::Error as _;
use std::future::{Future, ready};
use std::io::{self, ErrorKind};

use betterlite_core::api::speech_call::call::SpeechCall;
use betterlite_core::api::speech_call::error::{SpeechCallError, SpeechException, SpeechFailure};
use betterlite_core::api::speech_call::service::SpeechDispatch;
use betterlite_core::api::speech_chat_bridge::{
    SpeechCompletionCall, SpeechCompletionOutput, SpeechCompletions,
};
use betterlite_core::api::speech_providers::config_source::SpeechProviderConfigs;
use betterlite_core::api::speech_providers::operations::runway::map_failure;
use betterlite_core::api::speech_providers::operations::{ProviderSpeechOperations, SpeechClients};
use betterlite_error::envelope::WireField;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::openai_base_config::Object;
use betterlite_redact::secret::Redactor;
use futures_util::StreamExt as _;
use futures_util::stream;
use hyper::Error as HyperError;
use indexmap::IndexMap;

use super::super::calls::{AudioFailure, ServedSpeech, SpeechCallInput, generic_failure};
use super::support::{Routing, call_logging, has_slug};
use crate::state::ServerState;

pub(super) async fn speech(
    state: &ServerState,
    call: SpeechCallInput<'_>,
    deployment: &ChatDeployment,
) -> Result<ServedSpeech, AudioFailure> {
    let routing = Routing::new(state);
    let snapshot = state.shared.model_cost.load();
    let context = routing.context(&snapshot.catalog);
    let settings = &state.config.sections.speech_call;
    let configs = SpeechProviderConfigs::default();
    let clients = SpeechClients {
        shared: &state.shared.client,
        deployment: has_slug(&deployment.litellm_model, &["minimax", "runwayml"])
            .then_some(deployment.model_id.as_str()),
        fresh: |error: &TransportError| fresh_client(state, deployment, error),
    };
    let operations = ProviderSpeechOperations {
        transport: &clients,
        settings,
        secrets: &state.shared.live_secrets,
        credentials: Some(&state.shared.aws_credentials),
    };
    let dispatch = SpeechDispatch {
        settings,
        resolution: &context,
        transport: &state.shared.client,
        completions: &NoCompletions,
        configs: &configs,
        operations: &operations,
    };
    let request = request(call, deployment)?;
    let mut logging = call_logging(state, "speech", &request.model).map_err(|error| {
        AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
    })?;
    let audio = dispatch
        .speech(&request, &mut logging, &state.executor.redactor)
        .await
        .map_err(|error| failure(error, &deployment.litellm_model, &state.executor.redactor))?;
    Ok(served(audio, deployment))
}

fn fresh_client(
    state: &ServerState,
    deployment: &ChatDeployment,
    error: &TransportError,
) -> Option<ProxiedClient> {
    if let TransportError::Request(source) | TransportError::Body(source) = error {
        let mut cause = source.source();
        loop {
            let current = cause?;
            if let Some(protocol) = current.downcast_ref::<HyperError>()
                && (protocol.is_incomplete_message() || protocol.is_parse())
            {
                break;
            }
            if let Some(io_error) = current.downcast_ref::<io::Error>()
                && io_error.kind() == ErrorKind::UnexpectedEof
            {
                break;
            }
            cause = current.source();
        }
    }
    let index = state
        .executor
        .deployments
        .iter()
        .position(|entry| entry.model_id == deployment.model_id)?;
    let entry = state.config.model_list.get(index)?;
    let shared = &state.shared.client;
    let mut fresh = ProxiedClient::outbound_for_deployment(
        &shared.policy,
        &state.config,
        entry,
        &state.shared.environment,
    )
    .inspect_err(|source| tracing::warn!("could not renew the speech client: {source}"))
    .ok()?;
    fresh.tracker = shared.tracker.clone();
    Some(fresh)
}

fn request(
    call: SpeechCallInput<'_>,
    deployment: &ChatDeployment,
) -> Result<SpeechCall, AudioFailure> {
    if !has_slug(&deployment.litellm_model, &["minimax", "runwayml"]) {
        call.named_voice()?;
    }
    let options = call.options;
    let mut kwargs = Object::new();
    if !options.extra_headers.is_empty() {
        let headers = serde_json::to_value(&options.extra_headers).map_err(|source| {
            AudioFailure::Other(generic_failure(source.to_string(), None, None, None, None))
        })?;
        kwargs.insert(String::from("extra_headers"), headers);
    }
    Ok(SpeechCall {
        model: deployment.litellm_model.clone(),
        input: call.input.to_owned(),
        voice: call.voice,
        api_key: call.api_key.or_else(|| deployment.api_key.clone()),
        api_base: Some(deployment.api_base.clone()).filter(|base| !base.is_empty()),
        api_version: None,
        organization: deployment.organization.clone(),
        project: None,
        custom_llm_provider: None,
        base_url: None,
        max_retries: None,
        timeout_seconds: Some(deployment.timeout_seconds),
        metadata: None,
        response_format: options
            .response_format
            .map(|format| format.wire_name().to_owned()),
        speed: options.speed,
        instructions: options.instructions.clone(),
        headers: None,
        client: None,
        shared_session: None,
        aspeech: true,
        kwargs,
    })
}

pub(super) fn served(content: BinaryContent, deployment: &ChatDeployment) -> ServedSpeech {
    ServedSpeech {
        content_type: content_type(&content.headers),
        body: stream::once(ready(Ok::<Vec<u8>, HttpError>(content.body))).boxed(),
        model_id: deployment.model_id.clone(),
        api_base: deployment.api_base.clone(),
    }
}

fn content_type(headers: &IndexMap<String, String>) -> Option<String> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.clone())
}

fn failure(mut exception: SpeechException, model: &str, redactor: &Redactor) -> AudioFailure {
    if let Some(name) = model.strip_prefix("runwayml/")
        && let SpeechFailure::Class { class } = &exception.failure
    {
        exception.failure =
            SpeechFailure::Mapped(map_failure(class, &exception.message, name, redactor));
    }
    let (status, error_type, param) = match &exception.failure {
        SpeechFailure::Mapped(class) => {
            let metadata = class.metadata();
            (metadata.status_code, metadata.error_type, metadata.param)
        }
        // aspeech wraps a provider exception without a status in APIConnectionError.
        SpeechFailure::Class { .. } => (500, WireField::Null, WireField::Null),
    };
    let mut response = generic_failure(exception.message, None, None, Some(status), None);
    if has_slug(model, &["minimax", "runwayml"]) {
        // The shared audio renderer carries an explicit null type as an empty string.
        response.error_type = match error_type {
            WireField::Text(value) => value,
            WireField::Null => String::new(),
            WireField::Missing(_) => String::from("None"),
        };
        response.param = match param {
            WireField::Text(value) => Some(value),
            WireField::Null => None,
            WireField::Missing(_) => Some(String::from("None")),
        };
    }
    AudioFailure::Other(response)
}

struct NoCompletions;

impl SpeechCompletions for NoCompletions {
    type Error = SpeechCallError;
    fn speech_completion(
        &self,
        _call: SpeechCompletionCall<'_>,
    ) -> impl Future<Output = Result<SpeechCompletionOutput, SpeechCallError>> + Send {
        ready(Err(SpeechCallError::Internal {
            message: String::from("the speech bridge is not composed on the audio route"),
        }))
    }
}
