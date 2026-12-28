use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::edenai_common::EdenAiEnv;
use betterlite_openai::openai_base_config::Object;
use secrecy::SecretString;

use super::super::speech::prepare;
use crate::api::speech_http::{SpeechCall, SpeechParams};
use crate::api::speech_provider_contract::{SpeechHeaders, SpeechRequestInput};

#[test]
fn eden_speech_prefers_the_selected_config_and_omits_a_mapping_voice() {
    let params = SpeechParams {
        api_key: None,
        api_base: None,
        ssl_verify: None,
    };
    let options = Object::new();
    let call = || SpeechCall {
        model: "openai/tts-1",
        input: "hello",
        voice: None,
        optional_params: &options,
        litellm_params: &options,
        extra_headers: None,
        params: &params,
        timeout: None,
    };
    let env = EdenAiEnv {
        api_key: Some(SecretString::from("eden-key")),
        api_base: Some(String::from("https://mock/v3")),
        global_api_key: None,
    };
    let voice = SpeechVoice::Name(String::from("alloy"));
    let first = prepare(call(), Some(&voice), None, &env).unwrap();
    assert_eq!(first.call.voice, Some("alloy"));
    let selected = first.config();
    let empty = EdenAiEnv::default();
    let mapping = SpeechVoice::Options(Object::new());
    let second = prepare(call(), Some(&mapping), Some(selected), &empty).unwrap();
    assert_eq!(second.call.voice, None);
    let config = second.config();
    let headers = config.validate_environment(&SpeechHeaders::new(), "openai/tts-1", None, None);
    assert_eq!(headers.get("Authorization").unwrap(), "Bearer eden-key");
    assert_eq!(headers.get("Content-Type").unwrap(), "application/json");
    assert_eq!(
        config.complete_url("openai/tts-1", None, &options).unwrap(),
        "https://mock/v3/audio/speech"
    );
    let body = config.speech_request(&SpeechRequestInput {
        model: second.call.model,
        input: second.call.input,
        voice: second.call.voice,
        optional_params: &options,
        litellm_params: &options,
        headers: &headers,
    });
    let fields = body.dict_body.unwrap();
    assert!(!fields.contains_key("voice"));
    assert_eq!(fields.get("input").unwrap(), "hello");
    assert!(prepare(call(), None, None, &empty).is_err());
}
