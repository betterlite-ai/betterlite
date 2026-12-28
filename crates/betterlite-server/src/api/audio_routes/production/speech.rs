use std::error::Error as _;
use std::fmt::Display;
use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_config::tls::TlsPolicy;
use betterlite_core::api::runway::speech::response::task_limits;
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
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_http::tls::{TlsError, apply_policy};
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
    let tasks = task_client(state, &deployment.litellm_model).await?;
    let routing = Routing::new(state);
    let snapshot = state.shared.model_cost.load();
    let context = routing.context(&snapshot.catalog);
    let settings = &state.config.sections.speech_call;
    let configs = SpeechProviderConfigs::default();
    let clients = SpeechClients {
        shared: &state.shared.client,
        tasks: &tasks,
        deployment: has_slug(&deployment.litellm_model, &["minimax", "runwayml"])
            .then_some(deployment.model_id.as_str()),
        fresh: |error: &TransportError| fresh_client(state, deployment, retryable(error)),
    };
    let operations = ProviderSpeechOperations {
        transport: &clients,
        task_deadline: tasks.limits.read_timeout,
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

async fn task_client(state: &ServerState, model: &str) -> Result<ProxiedClient, AudioFailure> {
    if !model.starts_with("runwayml/") {
        return Ok(state.shared.client.clone());
    }
    let limits =
        task_limits(state.config.sections.routing_timeouts.global).map_err(client_failure)?;
    build_client(state, None, limits).await
}

fn retryable(error: &TransportError) -> bool {
    let TransportError::Request(source) = error else {
        return matches!(error, TransportError::Connect(_));
    };
    let mut cause = source.source();
    while let Some(current) = cause {
        if current
            .downcast_ref::<HyperError>()
            .is_some_and(|protocol| protocol.is_incomplete_message() || protocol.is_parse())
        {
            return true;
        }
        cause = current.source();
    }
    false
}

async fn fresh_client(
    state: &ServerState,
    deployment: &ChatDeployment,
    retry: bool,
) -> Option<ProxiedClient> {
    if !retry {
        return None;
    }
    let index = state
        .executor
        .deployments
        .iter()
        .position(|entry| entry.model_id == deployment.model_id)?;
    let entry = state.config.model_list.get(index)?;
    build_client(
        state,
        entry.litellm_params.ssl_verify,
        TransportLimits::DEFAULT,
    )
    .await
    .ok()
}

async fn build_client(
    state: &ServerState,
    verify: Option<bool>,
    limits: TransportLimits,
) -> Result<ProxiedClient, AudioFailure> {
    let shared = &state.shared.client;
    let tls = TlsPolicy::resolve(&state.config, &state.shared.environment, verify)
        .map_err(client_failure)?;
    let policy = Arc::clone(&shared.policy);
    // Applying TLS policy can read SSL_CERT_FILE synchronously.
    let mut client = shared
        .tracker
        .spawn_blocking(move || {
            let builder = apply_policy(base_builder(), &tls)?;
            ProxiedClient::build(builder, &policy, limits).map_err(TlsError::Http)
        })
        .await
        .map_err(client_failure)?
        .map_err(client_failure)?;
    client.tracker = shared.tracker.clone();
    client.network_mock = shared.network_mock;
    Ok(client)
}

fn client_failure<T>(source: T) -> AudioFailure
where
    T: Display,
{
    tracing::warn!("could not initialize the speech client: {source}");
    AudioFailure::Other(generic_failure(
        String::from("could not initialize the speech client"),
        None,
        None,
        None,
        None,
    ))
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
    if !has_slug(model, &["minimax", "runwayml"]) {
        return AudioFailure::Other(generic_failure(
            exception.message,
            None,
            None,
            Some(status),
            None,
        ));
    }
    // Classification needs the provider text, but an echoed credential must never reach hooks or callers.
    let message = format!("the speech provider request failed with status {status}");
    let mut response = generic_failure(message, None, None, Some(status), None);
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
