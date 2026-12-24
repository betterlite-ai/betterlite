use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::speech_call::Settings;
use betterlite_config::types::ProxyTrust;
use betterlite_context::media_config_selection::text_to_speech::TextToSpeechConfigTag;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::minimax_speech::error::MISSING_API_KEY_MESSAGE;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::{Value, json};

use super::super::minimax_config::MinimaxSpeechConfig;
use super::super::operations::ProviderSpeechOperations;
use super::{eleven_operation, object, options, reader, reads, secrets};
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::{
    SpeechConfigOperation as _, SpeechOperation, SpeechOperations as _,
};

// MiniMax answers JSON with the audio hex-encoded under data.audio; 617564696f is "audio"
const AUDIO_REPLY: &str = r#"{"data":{"audio":"617564696f"},"status":0}"#;

fn mock() -> Serving {
    serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            AUDIO_REPLY,
        ),
        Duration::ZERO,
    )
    .unwrap()
}

fn client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

// the MiniMax call as speech() hands it on: the config's mapped voice and options, the base and key in litellm_params
fn minimax_operation<'config>(
    config: &'config MinimaxSpeechConfig,
    voice: SpeechVoice,
    base: &str,
    key: Option<&str>,
) -> SpeechOperation<'config> {
    let (mapped_voice, mapped_params) = config.map_openai_params(
        "speech-02-hd",
        object(r#"{"speed":1.5}"#),
        &options(Some(voice), "{}"),
    );
    let mut litellm_params = object("{}");
    litellm_params.insert(String::from("api_base"), json!(base));
    if let Some(call_key) = key {
        litellm_params.insert(String::from("api_key"), json!(call_key));
    }
    let mut operation = eleven_operation(config);
    operation.provider = String::from("minimax");
    operation.config_tag = Some(TextToSpeechConfigTag::Minimax);
    operation.model = String::from("speech-02-hd");
    operation.voice = mapped_voice;
    operation.optional_params = mapped_params;
    operation.litellm_params = litellm_params;
    operation.extra_headers = None;
    operation
}

fn sent_body(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn speech_minimax_posts_the_t2a_body_with_bearer_the_call_key() {
    let served = mock();
    let base = format!("http://{}", served.address);
    let recording = reader(&[("MINIMAX_API_KEY", "reader-key")]);
    let live = secrets(&recording, None, &[]);
    let transport = client();
    let settings = Settings::default();
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &settings,
        secrets: &live,
        credentials: None,
    };
    let config = MinimaxSpeechConfig;
    let voice = SpeechVoice::Name(String::from("alloy"));
    let audio = operations
        .execute(minimax_operation(&config, voice, &base, Some("call-key")))
        .await
        .unwrap();
    let request = served.finish().unwrap();
    assert_eq!(audio.status, 200);
    assert_eq!(audio.body, b"audio");
    assert_eq!(request.line, "POST /v1/t2a_v2 HTTP/1.1");
    let head = request.head.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer call-key"), "{head}");
    assert!(head.contains("content-type: application/json"), "{head}");
    let body = sent_body(&request.body);
    assert_eq!(body["model"], json!("speech-02-hd"));
    assert_eq!(body["text"], json!("hello"));
    assert_eq!(body["stream"], json!(false));
    assert_eq!(body["output_format"], json!("hex"));
    assert_eq!(body["voice_setting"]["voice_id"], json!("male-qn-qingse"));
    assert_eq!(body["voice_setting"]["speed"].as_f64(), Some(1.5));
    assert_eq!(body["audio_setting"]["format"], json!("mp3"));
    assert!(reads(&recording).is_empty());
}

#[rstest]
#[case::the_reader_key_after_no_global_key(None, &["MINIMAX_API_KEY"], "bearer reader-key")]
#[case::litellm_api_key_before_the_variable(Some("global-key"), &[], "bearer global-key")]
#[tokio::test]
async fn speech_minimax_without_a_call_key_asks_for_minimax_api_key_after_litellm_api_key(
    #[case] global_key: Option<&str>,
    #[case] expected: &[&str],
    #[case] bearer: &str,
) {
    let served = mock();
    let base = format!("http://{}", served.address);
    let recording = reader(&[("MINIMAX_API_KEY", "reader-key")]);
    let live = secrets(&recording, None, &[]);
    let transport = client();
    let mut settings = Settings::default();
    settings.api_key = global_key.map(SecretString::from);
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &settings,
        secrets: &live,
        credentials: None,
    };
    let config = MinimaxSpeechConfig;
    let voice = SpeechVoice::Name(String::from("alloy"));
    operations
        .execute(minimax_operation(&config, voice, &base, None))
        .await
        .unwrap();
    let request = served.finish().unwrap();
    assert_eq!(reads(&recording), expected);
    let head = request.head.to_ascii_lowercase();
    assert!(head.contains(&format!("authorization: {bearer}")), "{head}");
}

#[tokio::test]
async fn speech_minimax_with_no_key_anywhere_raises_the_litellm_value_error() {
    let recording = reader(&[]);
    let live = secrets(&recording, None, &[]);
    let transport = client();
    let settings = Settings::default();
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &settings,
        secrets: &live,
        credentials: None,
    };
    let config = MinimaxSpeechConfig;
    let voice = SpeechVoice::Name(String::from("alloy"));
    let failure = operations
        .execute(minimax_operation(
            &config,
            voice,
            "http://127.0.0.1:9",
            None,
        ))
        .await
        .unwrap_err();
    let SpeechCallError::Sdk { class, message } = failure else {
        panic!("a missing MiniMax key is LiteLLM's ValueError, got {failure:?}");
    };
    assert_eq!(class, "ValueError");
    assert_eq!(message, MISSING_API_KEY_MESSAGE);
    assert_eq!(reads(&recording), ["MINIMAX_API_KEY"]);
}

#[rstest]
#[case::the_voice_id(
    r#"{"voice_id":"custom-voice","id":"other","name":"nova"}"#,
    "custom-voice"
)]
#[case::past_an_empty_voice_id(
    r#"{"voice_id":" ","id":"custom-voice","name":"nova"}"#,
    "custom-voice"
)]
#[case::the_name_last(r#"{"voice_id":"","id":"","name":"nova"}"#, "female-yujie")]
#[tokio::test]
async fn speech_minimax_dict_voice_sends_its_first_non_empty_id(
    #[case] fields: &str,
    #[case] expected: &str,
) {
    let served = mock();
    let base = format!("http://{}", served.address);
    let recording = reader(&[]);
    let live = secrets(&recording, None, &[]);
    let transport = client();
    let settings = Settings::default();
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &settings,
        secrets: &live,
        credentials: None,
    };
    let config = MinimaxSpeechConfig;
    let voice = SpeechVoice::Options(object(fields));
    operations
        .execute(minimax_operation(&config, voice, &base, Some("call-key")))
        .await
        .unwrap();
    let request = served.finish().unwrap();
    let body = sent_body(&request.body);
    assert_eq!(body["voice_setting"]["voice_id"], json!(expected));
}
