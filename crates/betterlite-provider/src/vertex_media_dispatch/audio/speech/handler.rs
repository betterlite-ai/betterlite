mod tests;
use super::{Call, Outgoing};
use crate::api::speech_http::{self, SpeechDeps, SpeechParams};
use crate::api::speech_provider_contract::{
    ClassAttribute, SpeechMappingOptions, SpeechRequestInput, TextToSpeechConfig,
};
use crate::prepared::body::convert;
use crate::vertex_media_dispatch::audio::AudioError;
use betterlite_core::api::studio_bindings::error::StudioBindingError;
use betterlite_core::api::studio_bindings::headers::header_map;
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_core::api::vector_store_http_write::service::{
    ClientSource, WriteRequest, WriteTransport,
};
use betterlite_http::client_kind::ClientKind;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::api::speech_provider_contract::{SpeechVoice, TextToSpeechRequestData};
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_prompts::arguments::json::Json;
use betterlite_vertex::studio_interactions::credentials::RequestHeaders;
use betterlite_vertex::vertex_lyria::mapping::SUPPORTED_OPENAI_PARAMS;
use betterlite_vertex::vertex_speech::{mapping, request::TTS_API_URL};
use http::HeaderMap;
use indexmap::IndexMap;
use std::time::Duration;

// Async mint and decode bracket the infallible config callbacks that pass the mapped request and reply.
impl TextToSpeechConfig for Outgoing {
    fn class_attributes(&self) -> IndexMap<String, ClassAttribute> {
        let mut attributes = IndexMap::new();
        if self.music {
            return attributes;
        }
        for (name, value) in [
            ("DEFAULT_LANGUAGE_CODE", mapping::DEFAULT_LANGUAGE_CODE),
            ("DEFAULT_VOICE_NAME", mapping::DEFAULT_VOICE_NAME),
            ("DEFAULT_AUDIO_ENCODING", mapping::DEFAULT_AUDIO_ENCODING),
            ("DEFAULT_SPEAKING_RATE", mapping::DEFAULT_SPEAKING_RATE),
            ("TTS_API_URL", TTS_API_URL),
        ] {
            attributes.insert(
                name.to_owned(),
                ClassAttribute::Value(Json::Text(value.to_owned())),
            );
        }
        for (name, entries) in [
            ("VOICE_MAPPINGS", mapping::VOICE_MAPPINGS),
            ("FORMAT_MAPPINGS", mapping::FORMAT_MAPPINGS),
        ] {
            let values = entries
                .into_iter()
                .map(|(key, value)| (key.to_owned(), Json::Text(value.to_owned())))
                .collect();
            attributes.insert(name.to_owned(), ClassAttribute::Value(Json::Object(values)));
        }
        attributes
    }

    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        let names: &[&str] = if self.music {
            &SUPPORTED_OPENAI_PARAMS
        } else {
            &["voice", "response_format", "speed"]
        };
        names.iter().copied().map(str::to_owned).collect()
    }

    fn map_openai_params(
        &self,
        model: &str,
        optional_params: Object,
        options: &SpeechMappingOptions,
    ) -> (Option<String>, Object) {
        let name = match &options.voice {
            Some(SpeechVoice::Name(name)) => Some(name.clone()),
            Some(SpeechVoice::Options(_)) | None => None,
        };
        let _ = model;
        (name, optional_params)
    }

    fn speech_request(&self, request: &SpeechRequestInput<'_>) -> TextToSpeechRequestData {
        let _ = request;
        TextToSpeechRequestData {
            dict_body: Some(self.body.clone()),
            ssml_body: None,
            headers: None,
        }
    }

    fn speech_response(&self, model: &str, raw_response: UpstreamResponse) -> BinaryContent {
        let _ = model;
        BinaryContent::from_response(raw_response)
    }
}

struct Source<'call, Transport> {
    transport: &'call Transport,
    headers: HeaderMap,
    timeout: Duration,
}

impl<Transport> ClientSource for Source<'_, Transport>
where
    Transport: TranscriptionTransport,
{
    type Client = Self;

    fn client(&self, _verify: Option<bool>) -> Result<Self, ClientError> {
        Ok(Self {
            transport: self.transport,
            headers: self.headers.clone(),
            timeout: self.timeout,
        })
    }
}

impl<Transport> WriteTransport for Source<'_, Transport>
where
    Transport: TranscriptionTransport,
{
    fn default_timeout(&self) -> Duration {
        self.timeout
    }

    async fn send(&self, request: WriteRequest) -> Result<UpstreamResponse, TransportError> {
        // Keep the minted bearer token out of the pre-call record.
        let mut headers = request.headers;
        headers.extend(self.headers.clone());
        self.transport
            .send(OutboundRequest {
                method: request.method,
                url: request.url,
                query: request.query,
                headers,
                body: request.body,
                deadline: request.timeout.unwrap_or(self.timeout),
            })
            .await
    }
}

fn build_source<'call, Transport: TranscriptionTransport>(
    transport: &'call Transport,
    headers: &RequestHeaders,
    timeout: Duration,
) -> Result<Source<'call, Transport>, StudioBindingError> {
    let mut mapped = header_map(headers)?;
    if let Some(value) = mapped.get_mut("authorization") {
        value.set_sensitive(true);
    }
    Ok(Source {
        transport,
        headers: mapped,
        timeout,
    })
}

pub(super) async fn execute<Transport: TranscriptionTransport>(
    transport: &Transport,
    call: &Call<'_, '_>,
    outgoing: &Outgoing,
    log: &mut LogContext<'_, '_>,
) -> Result<BinaryContent, AudioError> {
    let source = build_source(transport, &outgoing.headers, call.timeout)?;
    let deps = SpeechDeps {
        config: outgoing,
        source: &source,
        supplied: None,
    };
    let params = SpeechParams {
        api_key: None,
        api_base: Some(outgoing.url.clone()),
        ssl_verify: None,
    };
    let optional_params = convert(call.options)?;
    let litellm_params = call.litellm_params.handler_params()?;
    let request = speech_http::SpeechCall {
        model: call.model,
        input: call.input,
        voice: call.voice,
        optional_params: &optional_params,
        litellm_params: &litellm_params,
        extra_headers: Some(&call.options.extra_headers),
        params: &params,
        timeout: Some(call.timeout),
    };
    let result = match call.mode {
        ClientKind::Asynchronous => deps.async_text_to_speech_handler(&request, log).await,
        ClientKind::Sync => deps.text_to_speech_handler(&request, log).await,
    };
    Ok(result.map_err(AudioError::Handler)?.content)
}
