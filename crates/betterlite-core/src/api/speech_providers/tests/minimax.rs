use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_context::media_config_selection::text_to_speech::TextToSpeechConfigTag;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::serve;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::minimax_speech::error::MISSING_API_KEY_MESSAGE;
use betterlite_secret_managers::secret_lookup::live::fake::RecordingReader;
use rstest::rstest;

use super::super::minimax_config::MinimaxSpeechConfig;
use super::super::operations::ProviderSpeechOperations;
use super::{call_params, eleven_operation, object, options, reader, reads, secrets, sent_text};
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::{SpeechConfigOperation as _, SpeechOperations as _};

// MiniMax answers JSON with the audio hex-encoded under data.audio; 617564696f is "audio"
const AUDIO_REPLY: &str = r#"{"data":{"audio":"617564696f"},"status":0}"#;

// the MiniMax call as speech() hands it on, sent through a real client to a mock on its api_base when with_base
async fn minimax_call(
    recording: &Arc<RecordingReader>,
    litellm_settings: &str,
    voice: SpeechVoice,
    key: Option<&str>,
    with_base: bool,
) -> (Result<BinaryContent, SpeechCallError>, Option<Request>) {
    let headers = [("content-type", "application/json")];
    let served = serve(reply("200 OK", &headers, AUDIO_REPLY), Duration::ZERO).unwrap();
    let base = format!("http://{}", served.address);
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let transport = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let live = secrets(recording, None, &[]);
    let lookup = BTreeMap::<String, String>::new();
    let config = ConfigLoader { lookup }.load(litellm_settings).unwrap();
    let settings = config.sections.speech_call;
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &settings,
        secrets: &live,
        environment: &BTreeMap::new(),
        credentials: None,
    };
    let mapping = MinimaxSpeechConfig;
    let given = object(r#"{"speed":1.5}"#);
    let (mapped_voice, mapped_params) =
        mapping.map_openai_params("speech-02-hd", given, &options(Some(voice), "{}"));
    let mut operation = eleven_operation(&mapping);
    operation.provider = String::from("minimax");
    operation.config_tag = Some(TextToSpeechConfigTag::Minimax);
    operation.model = String::from("speech-02-hd");
    operation.voice = mapped_voice;
    operation.optional_params = mapped_params;
    // validate_environment updates the caller's dict in place, so these two lose to MiniMax's own
    let extra = r#"{"x-request-id":"speech-test","Authorization":"Bearer extra-key","Content-Type":"text/plain"}"#;
    operation.extra_headers = Some(object(extra));
    operation.litellm_params = call_params(with_base.then_some(base.as_str()), key);
    let answer = operations.execute(operation).await;
    // a call that never reached the mock leaves finish() an empty connection to read
    (answer, served.finish().ok())
}

#[tokio::test]
async fn speech_minimax_posts_the_t2a_body_with_bearer_the_call_key() {
    let recording = reader(&[("MINIMAX_API_KEY", "reader-key")]);
    let voice = SpeechVoice::Name(String::from("alloy"));
    let (answer, request) = minimax_call(&recording, "{}", voice, Some("call-key"), true).await;
    let audio = answer.unwrap();
    assert_eq!(audio.status, 200);
    assert_eq!(audio.body, b"audio");
    let sent = request.unwrap();
    assert_eq!(sent.line, "POST /v1/t2a_v2 HTTP/1.1");
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer call-key"), "{head}");
    assert!(head.contains("content-type: application/json"), "{head}");
    assert!(head.contains("x-request-id: speech-test"), "{head}");
    assert!(!head.contains("extra-key"), "{head}");
    assert!(!head.contains("text/plain"), "{head}");
    let body = object(&sent.body);
    assert_eq!(sent_text(&body, &["model"]), Some("speech-02-hd"));
    assert_eq!(sent_text(&body, &["text"]), Some("hello"));
    assert_eq!(sent_text(&body, &["output_format"]), Some("hex"));
    let voice_id = sent_text(&body, &["voice_setting", "voice_id"]);
    assert_eq!(voice_id, Some("male-qn-qingse"));
    let speed = object(r#"{"speed":1.5}"#);
    let sent_speed = body
        .get("voice_setting")
        .and_then(|setting| setting.get("speed"));
    assert_eq!(sent_speed, speed.get("speed"));
    assert_eq!(sent_text(&body, &["audio_setting", "format"]), Some("mp3"));
    assert!(reads(&recording).is_empty());
}

#[rstest]
#[case::the_reader_key_after_no_global_key("{}", &["MINIMAX_API_KEY"], "bearer reader-key")]
#[case::litellm_api_key_before_the_variable("litellm_settings: {api_key: global-key}", &[], "bearer global-key")]
#[tokio::test]
async fn speech_minimax_without_a_call_key_asks_for_minimax_api_key_after_litellm_api_key(
    #[case] litellm_settings: &str,
    #[case] expected: &[&str],
    #[case] bearer: &str,
) {
    let recording = reader(&[("MINIMAX_API_KEY", "reader-key")]);
    let voice = SpeechVoice::Name(String::from("alloy"));
    let (answer, request) = minimax_call(&recording, litellm_settings, voice, None, true).await;
    answer.unwrap();
    assert_eq!(reads(&recording), expected);
    let head = request.unwrap().head.to_ascii_lowercase();
    assert!(head.contains(&format!("authorization: {bearer}")), "{head}");
}

// LiteLLM raises inside validate_environment, so get_complete_url never asks for MINIMAX_API_BASE
#[rstest]
#[case::with_a_call_base(true)]
#[case::with_no_base_either(false)]
#[tokio::test]
async fn speech_minimax_with_no_key_anywhere_raises_the_litellm_value_error(
    #[case] with_base: bool,
) {
    let recording = reader(&[]);
    let voice = SpeechVoice::Name(String::from("alloy"));
    let (answer, request) = minimax_call(&recording, "{}", voice, None, with_base).await;
    let failure = answer.unwrap_err();
    let SpeechCallError::Sdk { class, message } = failure else {
        panic!("a missing MiniMax key is LiteLLM's ValueError, got {failure:?}");
    };
    assert_eq!(class, "ValueError");
    assert_eq!(message, MISSING_API_KEY_MESSAGE);
    assert_eq!(reads(&recording), ["MINIMAX_API_KEY"]);
    assert!(request.is_none());
}

#[rstest]
#[case::the_voice_id(
    r#"{"voice_id":"custom-voice","id":"other","name":"nova"}"#,
    "custom-voice"
)]
#[case::past_a_blank_voice_id(
    r#"{"voice_id":" ","id":"custom-voice","name":"nova"}"#,
    "custom-voice"
)]
#[case::the_name_last(r#"{"voice_id":"","id":"","name":"nova"}"#, "female-yujie")]
#[tokio::test]
async fn speech_minimax_dict_voice_sends_its_first_non_empty_id(
    #[case] fields: &str,
    #[case] expected: &str,
) {
    let recording = reader(&[]);
    let voice = SpeechVoice::Options(object(fields));
    let (answer, request) = minimax_call(&recording, "{}", voice, Some("call-key"), true).await;
    answer.unwrap();
    let body = object(&request.unwrap().body);
    let voice_id = sent_text(&body, &["voice_setting", "voice_id"]);
    assert_eq!(voice_id, Some(expected));
}
