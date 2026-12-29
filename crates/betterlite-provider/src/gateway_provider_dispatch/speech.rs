use betterlite_core::api::vector_store_http_write::service::{ClientSource, WriteTransport};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::api::speech_provider_contract::{SpeechVoice, TextToSpeechRequestData};
use betterlite_openai::edenai_common::EdenAiEnv;
use betterlite_openai::edenai_speech::{
    self, EdenAiSpeechError, PlanInput, SpeechPlan, SpeechReply,
};
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::openai_base_config::Object;
use indexmap::IndexMap;
use secrecy::SecretString;

use crate::api::speech_http::{SpeechCall, SpeechDeps, error::SpeechError};
use crate::api::speech_provider_contract::{
    ClassAttribute, SpeechHeaders, SpeechMappingOptions, SpeechRequestInput, TextToSpeechConfig,
    error::SpeechContractError,
};

enum Config<'call> {
    Selected(&'call dyn TextToSpeechConfig),
    Eden(SpeechPlan),
}

pub struct Prepared<'call> {
    pub call: SpeechCall<'call>,
    config: Config<'call>,
}

// The HTTP contract has infallible header validation. Resolve Eden credentials before it runs.
pub fn prepare<'call>(
    mut call: SpeechCall<'call>,
    voice: Option<&'call SpeechVoice>,
    selected: Option<&'call dyn TextToSpeechConfig>,
    env: &EdenAiEnv,
) -> Result<Prepared<'call>, EdenAiSpeechError> {
    call.voice = match voice {
        Some(SpeechVoice::Name(name)) => Some(name),
        Some(SpeechVoice::Options(_)) | None => None,
    };
    let config = match selected {
        Some(config) => Config::Selected(config),
        None => Config::Eden(edenai_speech::plan(&PlanInput {
            model: call.model,
            headers: &call
                .extra_headers
                .into_iter()
                .flatten()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            api_key: call.params.api_key.as_ref(),
            api_base: call.params.api_base.as_deref(),
            env,
        })?),
    };
    Ok(Prepared { call, config })
}

impl Prepared<'_> {
    #[must_use]
    pub fn config(&self) -> &dyn TextToSpeechConfig {
        match &self.config {
            Config::Eden(plan) => plan,
            Config::Selected(config) => *config,
        }
    }

    pub async fn dispatch<S>(
        &self,
        source: &S,
        log: &mut LogContext<'_, '_>,
    ) -> Result<SpeechReply, SpeechError>
    where
        S: ClientSource<Client: WriteTransport>,
    {
        let deps = SpeechDeps {
            config: self.config(),
            source,
            supplied: None,
        };
        let response = deps.async_text_to_speech_handler(&self.call, log).await?;
        let mut reply = SpeechReply {
            content: response.content,
            response_cost: None,
        };
        reply.set_response_cost();
        Ok(reply)
    }
}

impl TextToSpeechConfig for SpeechPlan {
    // The empty mapping is already the default of IndexMap.
    #[cfg_attr(test, mutants::skip)]
    fn class_attributes(&self) -> IndexMap<String, ClassAttribute> {
        IndexMap::new()
    }

    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        edenai_speech::SUPPORTED_PARAMS
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn map_openai_params(
        &self,
        _model: &str,
        optional_params: Object,
        options: &SpeechMappingOptions,
    ) -> (Option<String>, Object) {
        edenai_speech::map_openai_params(options.voice.as_ref(), &optional_params)
    }

    fn validate_environment(
        &self,
        _headers: &SpeechHeaders,
        _model: &str,
        _api_key: Option<&SecretString>,
        _api_base: Option<&str>,
    ) -> SpeechHeaders {
        self.headers.clone().into_iter().collect()
    }

    fn complete_url(
        &self,
        _model: &str,
        _api_base: Option<&str>,
        _params: &Object,
    ) -> Result<String, SpeechContractError> {
        Ok(self.url.clone())
    }

    fn speech_request(&self, request: &SpeechRequestInput<'_>) -> TextToSpeechRequestData {
        edenai_speech::transform_request(
            request.model,
            request.input,
            request.voice,
            request.optional_params,
        )
    }

    fn speech_response(&self, _model: &str, raw: UpstreamResponse) -> BinaryContent {
        BinaryContent::from_response(raw)
    }
}
