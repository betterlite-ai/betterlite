#![cfg(test)]

use super::{Outgoing, Source};
use crate::api::speech_provider_contract::{
    ClassAttribute, SpeechMappingOptions, TextToSpeechConfig as _,
};
use betterlite_core::api::vector_store_http_write::service::{
    ClientSource as _, WriteTransport as _,
};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_prompts::arguments::json::Json;
use betterlite_vertex::studio_interactions::credentials::RequestHeaders;
use http::HeaderMap;
use std::time::Duration;

#[test]
fn synthesis_contract() {
    let mut config = Outgoing {
        url: String::from("https://vertex.test"),
        headers: RequestHeaders::new(),
        body: Object::new(),
        music: false,
    };
    let attributes = config.get_config();
    assert_eq!(attributes.len(), 7);
    assert_eq!(
        attributes.get("DEFAULT_LANGUAGE_CODE"),
        Some(&ClassAttribute::Value(Json::Text(String::from("en-US"))))
    );
    assert_eq!(
        config.supported_openai_params("tts"),
        ["voice", "response_format", "speed"].as_slice()
    );
    let optional: Object = serde_json::from_str(r#"{"response_format":"wav"}"#).unwrap();
    let options = SpeechMappingOptions {
        voice: Some(SpeechVoice::Name(String::from("alloy"))),
        drop_params: false,
        kwargs: Object::new(),
    };
    let mapped = config.map_openai_params("tts", optional.clone(), &options);
    assert_eq!(mapped, (Some(String::from("alloy")), optional));
    config.music = true;
    assert!(config.get_config().is_empty());
    assert_eq!(
        config.supported_openai_params("lyria-002"),
        ["response_format"].as_slice()
    );
}

struct Unused;
impl TranscriptionTransport for Unused {
    async fn send(&self, _request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        panic!("resolving a client must not send a request");
    }
}

#[test]
fn speech_client_timeout() {
    let source = Source {
        transport: &Unused,
        headers: HeaderMap::new(),
        timeout: Duration::from_secs(8),
    };
    let client = source.client(None).unwrap();
    assert_eq!(client.default_timeout(), Duration::from_secs(8));
}
