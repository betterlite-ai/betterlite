use std::future::ready;

use betterlite_core::api::speech_call::call::SpeechCall;
use betterlite_core::api::speech_call::error::{SpeechCallError, SpeechException, SpeechFailure};
use betterlite_core::api::speech_call::service::SpeechDispatch;
use betterlite_core::api::speech_chat_bridge::{
    SpeechCompletionCall, SpeechCompletionOutput, SpeechCompletions,
};
use betterlite_core::api::speech_providers::config_source::SpeechProviderConfigs;
use betterlite_core::api::speech_providers::operations::ProviderSpeechOperations;
use betterlite_core::api::speech_providers::settings::SpeechProviderSettings;
use betterlite_http::error::HttpError;
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::openai_base_config::Object;
use futures_util::StreamExt as _;
use futures_util::stream;
use indexmap::IndexMap;
use serde_json::Value;

use super::super::calls::{AudioFailure, ServedSpeech, SpeechCallInput, generic_failure};
use super::support::{Routing, call_logging};
use crate::state::ServerState;

// speech() over the native operations: ElevenLabs and Polly build and post their own requests.
pub(super) async fn speech(
    state: &ServerState,
    call: SpeechCallInput<'_>,
    deployment: &ChatDeployment,
) -> Result<ServedSpeech, AudioFailure> {
    let routing = Routing::new(state);
    let context = routing.context(state);
    let providers = SpeechProviderSettings::load(&routing.environment);
    let settings = &state.config.sections.speech_call;
    let configs = SpeechProviderConfigs::default();
    let operations = ProviderSpeechOperations {
        transport: &state.shared.client,
        settings,
        providers: &providers,
        environment: &routing.environment,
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
    let request = request(&call, deployment);
    let mut logging = call_logging(state, "speech", &request.model).map_err(logging_failure)?;
    let content = dispatch
        .speech(&request, &mut logging, &state.executor.redactor)
        .await
        .map_err(failure)?;
    Ok(served(content, deployment))
}

// The speech() arguments the route's JSON carries, with no preset client or session.
fn request(call: &SpeechCallInput<'_>, deployment: &ChatDeployment) -> SpeechCall {
    let options = call.options;
    let mut kwargs = Object::new();
    if !options.extra_headers.is_empty() {
        let headers = options
            .extra_headers
            .iter()
            .map(|(name, value)| (name.clone(), Value::String(value.clone())))
            .collect();
        kwargs.insert(String::from("extra_headers"), Value::Object(headers));
    }
    SpeechCall {
        model: deployment.litellm_model.clone(),
        input: call.input.to_owned(),
        voice: Some(SpeechVoice::Name(call.voice.to_owned())),
        api_key: deployment.api_key.clone(),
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
    }
}

// The provider's content type wins; the route falls back to the requested response format.
fn served(content: BinaryContent, deployment: &ChatDeployment) -> ServedSpeech {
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

fn failure(exception: SpeechException) -> AudioFailure {
    let status = match &exception.failure {
        SpeechFailure::Mapped(class) => class.metadata().status_code,
        SpeechFailure::Class { .. } => 500,
    };
    AudioFailure::Other(generic_failure(
        exception.message,
        None,
        None,
        Some(status),
        None,
    ))
}

fn logging_failure(error: LoggingStateError) -> AudioFailure {
    AudioFailure::Other(generic_failure(error.to_string(), None, None, None, None))
}

// The bridge belongs to the Gemini and Vertex branches, which this composition does not serve.
struct NoCompletions;

impl SpeechCompletions for NoCompletions {
    type Error = SpeechCallError;

    async fn speech_completion(
        &self,
        _call: SpeechCompletionCall<'_>,
    ) -> Result<SpeechCompletionOutput, SpeechCallError> {
        Err(SpeechCallError::Internal {
            message: String::from("the speech bridge is not composed on the audio route"),
        })
    }
}
