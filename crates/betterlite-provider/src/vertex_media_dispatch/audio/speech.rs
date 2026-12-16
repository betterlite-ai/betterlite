use super::{Audio, AudioError, Target, post};
use crate::operation::OperationError;
use crate::prepared::body::convert;
use betterlite_context::media_config_selection::text_to_speech::{
    TextToSpeechConfigTag, select_text_to_speech,
};
use betterlite_core::api::studio_bindings::headers::header_map;
use betterlite_core::api::vertex_media_bindings::{SNIFF_AUDIO, SpeechCall, SpeechInput};
use betterlite_openai::files::transport::StreamReply;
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
use futures_util::stream;
use http::HeaderMap;
use std::collections::BTreeMap;
use url::Url;

struct Outgoing {
    url: String,
    headers: RequestHeaders,
    body: Vec<u8>,
}

type Call<'call> = SpeechCall<'call, &'call Target>;

impl<Transport: TranscriptionTransport> Audio<'_, Transport> {
    pub async fn speech(&self, input: SpeechInput<'_>) -> Result<SpeechResponse, AudioError> {
        let call = input.dispatch(&self.target);
        let overlay = LyriaOverlay {
            runtime: &BTreeMap::new(),
            bundled: self.catalog,
        };
        let music = overlay.model_info(call.model).is_some();
        let tag = select_text_to_speech(call.model, call.provider, music);
        let outgoing = if tag == Some(TextToSpeechConfigTag::VertexAILyria) {
            self.lyria(&call, &overlay).await?
        } else if tag == Some(TextToSpeechConfigTag::VertexAI) {
            self.synthesize(&call).await?
        } else {
            return Err(AudioError::Operation(
                OperationError::UnsupportedOperation {
                    provider: "vertex_ai".to_owned(),
                    operation: "speech".to_owned(),
                },
            ));
        };
        let headers = header_map(&outgoing.headers)?;
        let reply = post(
            self.transport,
            Url::parse(&outgoing.url)?,
            headers,
            outgoing.body,
            call.timeout,
        )
        .await?;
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

    async fn synthesize(&self, call: &Call<'_>) -> Result<Outgoing, AudioError> {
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
        let mapped =
            mapping::map_openai_params(voice.as_ref(), &options, &mapping::SpeechKwargs::default());
        let params = call.litellm_params;
        let request = synthesis::SpeechCall {
            input: call.input,
            voice: call.voice,
            mapping: &mapped,
            voice_dict: None,
            credentials: params.credentials.as_ref(),
            project: params.project.as_deref(),
            location: params.location.as_deref(),
        };
        let prepared =
            synthesis::prepare_request(self.mint, &request, &call.options.extra_headers).await?;
        Ok(Outgoing {
            url: synthesis::complete_url(params.api_base.as_deref()),
            headers: prepared.headers,
            body: serde_json::to_vec(&prepared.body)?,
        })
    }

    async fn lyria(
        &self,
        call: &Call<'_>,
        overlay: &LyriaOverlay<'_>,
    ) -> Result<Outgoing, AudioError> {
        let drop = music::DropParams {
            call: self.drop.request,
            global: self.drop.global,
        };
        let mapped =
            music::map_openai_params(overlay, call.model, &convert(call.options)?, None, drop)?;
        let params = call.litellm_params;
        let request = lyria::LyriaCall {
            model: call.model,
            input: call.input,
            optional_params: &mapped.params,
            api_base: params.api_base.as_deref(),
            credentials: params.credentials.as_ref(),
            project: params.project.as_deref(),
            location: params.location.as_deref(),
        };
        let prepared =
            lyria::prepare_request(self.mint, overlay, &request, &call.options.extra_headers)
                .await?;
        Ok(Outgoing {
            url: prepared.url,
            headers: prepared.headers,
            body: serde_json::to_vec(&prepared.body)?,
        })
    }
}

fn binary_response(audio: BinaryAudio) -> SpeechResponse {
    let mut response = SpeechResponse::from(StreamReply {
        status: audio.status,
        headers: HeaderMap::new(),
        body: Box::pin(stream::iter([Ok(audio.bytes)])),
    });
    response.content_type = audio.content_type;
    response
}
