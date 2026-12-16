#![cfg(test)]
use super::{SNIFF_AUDIO, SpeechInput};
use betterlite_http::client_kind::ClientKind;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::speech::client::SuppliedClient;
use betterlite_openai::speech::request::SpeechOptions;
use secrecy::SecretString;
use std::time::Duration;
use url::Url;

#[test]
fn object_voice_name() {
    let voice: SpeechVoice =
        serde_json::from_str(r#"{"name":"fr-FR-A","languageCode":"en-US"}"#).unwrap();
    assert_eq!(super::voice_name(Some(&voice)), Some("fr-FR-A"));
}

#[test]
fn empty_voice_object() {
    let voice: SpeechVoice = serde_json::from_str("{}").unwrap();
    assert_eq!(super::voice_name(Some(&voice)), None);
    assert_eq!(super::voice_name(None), None);
}

#[test]
fn speech_client_reset() {
    let client = SuppliedClient {
        kind: ClientKind::Sync,
        api_key: None,
        base_url: Url::parse("https://unused.test").unwrap(),
        timeout: Duration::from_secs(8),
        max_retries: 3,
        organization: None,
        project: None,
    };
    let key = SecretString::from("unused");
    let voice = SpeechVoice::Name(String::from("nova"));
    let options = SpeechOptions::default();
    let mut request = SpeechInput {
        model: "tts",
        input: "hello",
        voice: Some(&voice),
        options: &options,
        aspeech: true,
        api_key: Some(&key),
        client: Some(&client),
        timeout: Duration::from_secs(2),
    };
    let async_call = request.dispatch(());
    assert!(async_call.client.is_none());
    assert_eq!(async_call.provider, ProviderId::VertexAi);
    assert_eq!(async_call.mode, ClientKind::Asynchronous);
    assert_eq!(async_call.voice, Some("nova"));
    assert_eq!(async_call.input, "hello");
    assert_eq!(async_call.model, "tts");
    assert_eq!(async_call.timeout, Duration::from_secs(2));
    request.aspeech = false;
    assert_eq!(request.dispatch(()).mode, ClientKind::Sync);
}

#[test]
fn audio_sniffer_uses_signature() {
    assert_eq!(SNIFF_AUDIO(b"ID3abc").as_deref(), Some("audio/mpeg"));
    assert_eq!(SNIFF_AUDIO(b"unknown"), None);
}

#[test]
fn edit_sniffs_image_bytes() {
    assert_eq!(super::IMAGE_MIME(b"GIF89a"), "image/gif");
    assert_eq!(super::IMAGE_MIME(b"unknown"), "image/png");
}
