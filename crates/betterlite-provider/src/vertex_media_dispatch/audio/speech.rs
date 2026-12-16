mod handler;
use super::{Audio, AudioError, Target};
use crate::operation::OperationError;
use crate::prepared::body::convert;
use betterlite_context::media_config_selection::text_to_speech::{
    TextToSpeechConfigTag, select_text_to_speech,
};
use betterlite_core::api::vertex_media_bindings::{SNIFF_AUDIO, SpeechCall, SpeechInput};
use betterlite_http::error::HttpError;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::files::transport::StreamReply;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::speech::result::SpeechResponse;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_vertex::model_policy::lyria::LyriaOverlay;
use betterlite_vertex::studio_interactions::credentials::RequestHeaders;
use betterlite_vertex::vertex_lyria::{
    audio::{LyriaDecode, decode_lyria_audio},
    mapping as music, request as lyria,
};
use betterlite_vertex::vertex_speech::{
    audio::{BinaryAudio, decode_vertex_speech_audio},
    mapping, request as synthesis,
};
use futures_util::stream::{self, StreamExt as _};
use http::HeaderMap;
use serde::Serialize;
use std::collections::BTreeMap;

struct Outgoing {
    url: String,
    headers: RequestHeaders,
    body: Object,
    music: bool,
}

type Call<'call, 'params> = SpeechCall<'call, &'params Target>;

impl<Transport: TranscriptionTransport> Audio<'_, Transport> {
    pub async fn speech(
        &self,
        input: SpeechInput<'_>,
        log: &mut LogContext<'_, '_>,
    ) -> Result<SpeechResponse, AudioError> {
        let call = input.dispatch(&self.target);
        let overlay = LyriaOverlay {
            runtime: &BTreeMap::new(),
            bundled: self.catalog,
        };
        let music = overlay.model_info(call.model).is_some();
        let tag = select_text_to_speech(call.model, call.provider, music);
        let outgoing = self.prepare_audio(tag, &call, &overlay).await?;
        let reply = handler::execute(self.transport, &call, &outgoing, log).await?;
        let audio = if music {
            let decode = LyriaDecode {
                model: call.model,
                status: reply.status,
                body: &reply.body,
            };
            decode_lyria_audio(&overlay, &decode, &SNIFF_AUDIO)?
        } else {
            decode_vertex_speech_audio(&reply.body, &SNIFF_AUDIO)?
        };
        Ok(binary_response(audio))
    }

    async fn prepare_audio(
        &self,
        tag: Option<TextToSpeechConfigTag>,
        call: &Call<'_, '_>,
        overlay: &LyriaOverlay<'_>,
    ) -> Result<Outgoing, AudioError> {
        if tag == Some(TextToSpeechConfigTag::VertexAILyria) {
            return self.prepare_lyria(call, overlay).await;
        }
        if tag == Some(TextToSpeechConfigTag::VertexAI) {
            return self.prepare_synthesis(call).await;
        }
        Err(AudioError::Operation(
            OperationError::UnsupportedOperation {
                provider: "vertex_ai".to_owned(),
                operation: "speech".to_owned(),
            },
        ))
    }

    async fn prepare_lyria(
        &self,
        call: &Call<'_, '_>,
        overlay: &LyriaOverlay<'_>,
    ) -> Result<Outgoing, AudioError> {
        let mapped = music::map_openai_params(
            overlay,
            call.model,
            &convert(call.options)?,
            None,
            music::DropParams {
                call: self.drop.request,
                global: self.drop.global,
            },
        )?;
        let request = lyria::LyriaCall {
            model: call.model,
            input: call.input,
            optional_params: &mapped.params,
            api_base: call.litellm_params.api_base.as_deref(),
            credentials: call.litellm_params.credentials.as_ref(),
            project: call.litellm_params.project.as_deref(),
            location: call.litellm_params.location.as_deref(),
        };
        let prepared =
            lyria::prepare_request(self.mint, overlay, &request, &call.options.extra_headers)
                .await?;
        prepared_outgoing(prepared.url, prepared.headers, prepared.body, true)
    }

    async fn prepare_synthesis(&self, call: &Call<'_, '_>) -> Result<Outgoing, AudioError> {
        let mapped = speech_mapping(call);
        let request = synthesis::SpeechCall {
            input: call.input,
            voice: call.voice,
            mapping: &mapped,
            voice_dict: None,
            credentials: call.litellm_params.credentials.as_ref(),
            project: call.litellm_params.project.as_deref(),
            location: call.litellm_params.location.as_deref(),
        };
        let prepared =
            synthesis::prepare_request(self.mint, &request, &call.options.extra_headers).await?;
        prepared_outgoing(
            synthesis::complete_url(call.litellm_params.api_base.as_deref()),
            prepared.headers,
            prepared.body,
            false,
        )
    }
}

fn speech_mapping(call: &Call<'_, '_>) -> mapping::SpeechMapping {
    let options = mapping::SpeechOptionalParams {
        response_format: call
            .options
            .response_format
            .map(|format| format.wire_name().to_owned()),
        speed: call.options.speed,
    };
    let voice = call
        .voice
        .map(|name| mapping::SpeechVoice::Name(name.to_owned()));
    mapping::map_openai_params(voice.as_ref(), &options, &mapping::SpeechKwargs::default())
}

fn prepared_outgoing<T: Serialize>(
    url: String,
    headers: RequestHeaders,
    body: T,
    music: bool,
) -> Result<Outgoing, AudioError> {
    Ok(Outgoing {
        url,
        headers,
        body: convert(body)?,
        music,
    })
}

fn binary_response(audio: BinaryAudio) -> SpeechResponse {
    let mut response = SpeechResponse::from(StreamReply {
        status: audio.status,
        headers: HeaderMap::new(),
        body: stream::iter([Ok::<Vec<u8>, HttpError>(audio.bytes)]).boxed(),
    });
    response.content_type = audio.content_type;
    response
}
