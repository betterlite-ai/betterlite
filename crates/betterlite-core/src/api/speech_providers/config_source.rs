use betterlite_config::sections::speech_call::Settings;
use betterlite_context::media_config_selection::text_to_speech::TextToSpeechConfigTag;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::edenai_common::EdenAiEnv;
use betterlite_openai::edenai_image::media::PlanInput;
use betterlite_openai::edenai_speech::{self, SpeechPlan};
use betterlite_openai::openai_base_config::{Headers, Object};
use betterlite_openai::request::is_credential_header;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use super::minimax_config::MinimaxConfig;
use super::operations::{call_base, call_key, extra_headers, json_request, provider_error};
use super::runway_config::RunwayConfig;
use crate::api::polly::speech::config::PollySpeechConfig;
use crate::api::resource_sdk_settings::live_chains::{ReadAs, live_value};
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::{
    SpeechConfigOperation, SpeechConfigSource, SpeechMappingOptions, SpeechOperation,
};
use crate::api::speech_providers::elevenlabs::ElevenLabsSpeechConfig;

pub struct SpeechProviderConfigs {
    pub elevenlabs: ElevenLabsSpeechConfig,
    pub polly: PollySpeechConfig,
}
impl Default for SpeechProviderConfigs {
    fn default() -> Self {
        Self {
            elevenlabs: ElevenLabsSpeechConfig,
            polly: PollySpeechConfig,
        }
    }
}
impl SpeechConfigSource for SpeechProviderConfigs {
    fn is_lyria_model(&self, _model: &str) -> bool {
        false
    }
    fn config(&self, tag: TextToSpeechConfigTag) -> Option<&dyn SpeechConfigOperation> {
        match tag {
            TextToSpeechConfigTag::ElevenLabs => Some(&self.elevenlabs),
            TextToSpeechConfigTag::AWSPolly => Some(&self.polly),
            TextToSpeechConfigTag::RunwayML => Some(&RunwayConfig),
            TextToSpeechConfigTag::Minimax => Some(&MinimaxConfig),
            TextToSpeechConfigTag::EdenAI => Some(&EdenConfig),
            TextToSpeechConfigTag::AzureAVA
            | TextToSpeechConfigTag::VertexAILyria
            | TextToSpeechConfigTag::VertexAI
            | TextToSpeechConfigTag::Mistral => None,
        }
    }
}

pub(super) struct EdenConfig;

impl SpeechConfigOperation for EdenConfig {
    fn map_openai_params(
        &self,
        _model: &str,
        optional_params: Object,
        options: &SpeechMappingOptions,
    ) -> (Option<SpeechVoice>, Object) {
        let (voice, params) =
            edenai_speech::map_openai_params(options.voice.as_ref(), &optional_params);
        (voice.map(SpeechVoice::Name), params)
    }
}

pub(super) async fn eden_request(
    operation: &SpeechOperation<'_>,
    settings: &Settings,
    secrets: &LiveSecrets,
) -> Result<OutboundRequest, SpeechCallError> {
    let key = call_key(operation);
    let tiers =
        [key.as_ref(), settings.api_key.as_ref()].map(|tier| tier.map(SecretString::expose_secret));
    let api_key = live_value(secrets, &tiers, &["EDENAI_API_KEY"], ReadAs::Secret).await?;
    let base = live_value(
        secrets,
        &[call_base(operation)],
        &["EDENAI_API_BASE"],
        ReadAs::SecretStr,
    )
    .await?;
    let plan = edenai_speech::plan(&PlanInput {
        model: &operation.model,
        headers: &Headers::new(),
        api_key: api_key.as_ref(),
        api_base: base.as_ref().map(SecretString::expose_secret),
        env: &EdenAiEnv::default(),
    })
    .map_err(|error| provider_error(401, error.to_string()))?;
    encode_eden(operation, &plan)
}

fn encode_eden(
    operation: &SpeechOperation<'_>,
    plan: &SpeechPlan,
) -> Result<OutboundRequest, SpeechCallError> {
    let mut headers = header_map(&plan.headers).map_err(|error| SpeechCallError::Internal {
        message: error.to_string(),
    })?;
    headers.extend(extra_headers(operation.extra_headers.as_ref())?);
    for (name, value) in &mut headers {
        value.set_sensitive(value.is_sensitive() || is_credential_header(name.as_str()));
    }
    let voice = match &operation.voice {
        Some(SpeechVoice::Name(name)) => Some(name.as_str()),
        Some(SpeechVoice::Options(_)) | None => None,
    };
    let body = edenai_speech::request_body(
        &operation.model,
        &operation.input,
        voice,
        &operation.optional_params,
    )
    .into_iter()
    .collect();
    json_request(operation.timeout_seconds, &plan.url, headers, &body)
}
