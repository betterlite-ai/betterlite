#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::speech_call::Settings;
use betterlite_config::types::ProxyTrust;
use betterlite_context::media_config_selection::text_to_speech::TextToSpeechConfigTag;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use http::HeaderMap;
use url::Url;

use super::{SpeechProviderConfigs, SpeechRequestCapture, eleven_operation, object, options};
use crate::api::runway::tasks::poll::TaskTransport;
use crate::api::runway::video_lifecycle::artifact::ArtifactTransport;
use crate::api::speech_call::operations::{
    SpeechConfigSource as _, SpeechOperation, SpeechOperationKind,
};

pub(super) fn client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

pub(super) fn globals() -> Settings {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    loader
        .load("litellm_settings: {api_key: global, api_base: 'https://global.test'}")
        .unwrap()
        .sections
        .speech_call
}

pub(super) fn mapped_call<'config>(
    configs: &'config SpeechProviderConfigs,
    tag: TextToSpeechConfigTag,
    voice: Option<SpeechVoice>,
    params: &str,
) -> SpeechOperation<'config> {
    let (provider, model, kind) = match tag {
        TextToSpeechConfigTag::Minimax => ("minimax", "speech-02-hd", SpeechOperationKind::Generic),
        TextToSpeechConfigTag::RunwayML => (
            "runwayml",
            "eleven_multilingual_v2",
            SpeechOperationKind::Dispatch,
        ),
        TextToSpeechConfigTag::ElevenLabs
        | TextToSpeechConfigTag::AWSPolly
        | TextToSpeechConfigTag::AzureAVA
        | TextToSpeechConfigTag::VertexAILyria
        | TextToSpeechConfigTag::VertexAI
        | TextToSpeechConfigTag::Mistral
        | TextToSpeechConfigTag::EdenAI => panic!("unexpected provider"),
    };
    let config = configs.config(tag).unwrap();
    let (mapped, optional_params) =
        config.map_openai_params(model, object(params), &options(voice, "{}"));
    SpeechOperation {
        kind,
        provider: provider.to_owned(),
        model: model.to_owned(),
        config_tag: Some(tag),
        voice: mapped,
        optional_params,
        litellm_params: object("{}"),
        timeout_seconds: 10.0,
        ..eleven_operation(config)
    }
}

impl TaskTransport for SpeechRequestCapture {
    async fn get(
        &self,
        _url: Url,
        _headers: HeaderMap,
    ) -> Result<UpstreamResponse, TransportError> {
        panic!("this call must not poll")
    }
}

impl ArtifactTransport for SpeechRequestCapture {
    async fn fetch(
        &self,
        _request: OutboundRequest,
        _max_bytes: usize,
    ) -> Result<UpstreamResponse, TransportError> {
        panic!("this call must not download audio")
    }
}
