#![cfg(test)]

use betterlite_http::proxy::UpstreamResponse;
use http::HeaderMap;
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde_json::Value;

use super::{
    EdenAiSpeechError, PlanInput, SUPPORTED_PARAMS, map_openai_params, plan, request_body,
    transform_request, transform_response,
};
use crate::api::speech_provider_contract::SpeechVoice;
use crate::edenai_common::{EDENAI_API_BASE, EDENAI_COST_HEADER, EdenAiEnv};
use crate::openai_base_config::{Headers, Object};

fn key(text: &str) -> SecretString {
    SecretString::from(text.to_owned())
}

fn environment(api_key: Option<&str>, api_base: Option<&str>) -> EdenAiEnv {
    EdenAiEnv {
        api_key: api_key.map(key),
        api_base: api_base.map(str::to_owned),
        global_api_key: None,
    }
}

fn caller_headers(pairs: &[(&str, &str)]) -> Headers {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn object(text: &str) -> Object {
    serde_json::from_str(text).expect("the JSON fixture")
}

#[test]
fn supported_params_are_the_four_eden_keys() {
    assert_eq!(
        SUPPORTED_PARAMS,
        ["voice", "response_format", "speed", "instructions"]
    );
}

#[test]
fn map_openai_params_keeps_a_string_voice() {
    let optional = object(r#"{"response_format": "mp3", "unknown": 1}"#);
    let (voice, mapped) =
        map_openai_params(Some(&SpeechVoice::Name(String::from("alloy"))), &optional);
    assert_eq!(voice, Some(String::from("alloy")));
    assert_eq!(mapped, optional);
}

#[test]
fn map_openai_params_drops_an_options_voice() {
    let optional = object(r#"{"speed": 1.5}"#);
    let (voice, mapped) = map_openai_params(
        Some(&SpeechVoice::Options(object(r#"{"id": "alloy"}"#))),
        &optional,
    );
    assert_eq!(voice, None);
    assert_eq!(mapped, optional);
}

#[test]
fn map_openai_params_without_a_voice_keeps_the_optional_params() {
    let optional = object(r#"{"unknown": null}"#);
    let (voice, mapped) = map_openai_params(None, &optional);
    assert_eq!(voice, None);
    assert_eq!(mapped, optional);
}

#[test]
fn plan_uses_the_eden_path_and_json_headers() {
    let env = environment(Some("environment"), None);
    let headers = caller_headers(&[("Content-Type", "text/plain"), ("x-trace", "1")]);
    let planned = plan(&PlanInput {
        model: "m",
        headers: &headers,
        api_key: Some(&key("explicit")),
        api_base: Some("https://proxy.example/v3/"),
        env: &env,
    })
    .unwrap();
    assert_eq!(planned.url, "https://proxy.example/v3/audio/speech");
    assert_eq!(
        planned.headers.get("Authorization").map(String::as_str),
        Some("Bearer explicit")
    );
    assert_eq!(
        planned.headers.get("Content-Type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        planned.headers.get("x-trace").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        planned
            .headers
            .keys()
            .filter(|name| name.eq_ignore_ascii_case("content-type"))
            .count(),
        1
    );
}

#[test]
fn plan_reads_the_environment_key_and_base() {
    let env = environment(Some("environment"), Some("https://gateway.example/v3"));
    let planned = plan(&PlanInput {
        model: "m",
        headers: &Headers::new(),
        api_key: None,
        api_base: None,
        env: &env,
    })
    .unwrap();
    assert_eq!(planned.url, "https://gateway.example/v3/audio/speech");
    assert_eq!(
        planned.headers.get("Authorization").map(String::as_str),
        Some("Bearer environment")
    );
}

#[test]
fn plan_uses_the_default_base_without_any_base() {
    let env = environment(Some("key"), None);
    let planned = plan(&PlanInput {
        model: "m",
        headers: &Headers::new(),
        api_key: None,
        api_base: None,
        env: &env,
    })
    .unwrap();
    assert_eq!(planned.url, format!("{EDENAI_API_BASE}/audio/speech"));
}

#[test]
fn plan_without_a_key_is_the_missing_key_error() {
    let env = environment(None, None);
    let Err(error) = plan(&PlanInput {
        model: "m",
        headers: &Headers::new(),
        api_key: None,
        api_base: None,
        env: &env,
    }) else {
        panic!("a missing key must fail");
    };
    assert!(matches!(&error, EdenAiSpeechError::MissingKey(_)));
}

#[test]
fn request_body_keeps_the_declared_order() {
    let body = request_body(
        "tts-1",
        "hello",
        Some("alloy"),
        &object(r#"{"response_format": "mp3", "speed": 1.5}"#),
    );
    let names: Vec<&str> = body.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        ["model", "input", "voice", "response_format", "speed"]
    );
    assert_eq!(body.get("model"), Some(&Value::from("tts-1")));
    assert_eq!(body.get("input"), Some(&Value::from("hello")));
    assert_eq!(body.get("voice"), Some(&Value::from("alloy")));
    assert_eq!(body.get("response_format"), Some(&Value::from("mp3")));
    assert_eq!(body.get("speed"), Some(&Value::from(1.5_f64)));
}

#[test]
fn request_body_lets_a_duplicate_optional_param_win_in_place() {
    let body = request_body(
        "tts-1",
        "hello",
        Some("alloy"),
        &object(r#"{"model": "other", "input": "other", "voice": "nova"}"#),
    );
    let names: Vec<&str> = body.keys().map(String::as_str).collect();
    assert_eq!(names, ["model", "input", "voice"]);
    assert_eq!(body.get("model"), Some(&Value::from("other")));
    assert_eq!(body.get("input"), Some(&Value::from("other")));
    assert_eq!(body.get("voice"), Some(&Value::from("nova")));
}

#[test]
fn request_body_drops_null_optional_params() {
    let body = request_body(
        "tts-1",
        "hello",
        None,
        &object(r#"{"speed": null, "instructions": "calm"}"#),
    );
    assert_eq!(body.get("speed"), None);
    assert_eq!(body.get("instructions"), Some(&Value::from("calm")));
    assert_eq!(body.get("voice"), None);
}

#[test]
fn request_body_adds_an_optional_voice_without_a_chosen_one() {
    let body = request_body("m", "hi", None, &object(r#"{"voice": "nova"}"#));
    assert_eq!(body.get("voice"), Some(&Value::from("nova")));
}

#[test]
fn transform_request_returns_only_a_dict_body() {
    let data = transform_request("m", "hi", None, &Object::new());
    assert_eq!(
        data.dict_body,
        Some(object(r#"{"model":"m","input":"hi"}"#))
    );
    assert_eq!(data.ssml_body, None);
    assert_eq!(data.headers, None);
}

#[test]
fn binary_reply_keeps_the_audio_and_replaces_or_clears_the_charge() {
    let mut headers = HeaderMap::new();
    headers.insert(EDENAI_COST_HEADER, "0.25".parse().unwrap());
    let mut reply = transform_response(UpstreamResponse {
        status: 200,
        headers,
        body: vec![0, 255, 1],
    });
    assert_eq!(reply.content.body, [0, 255, 1]);
    assert_eq!(reply.response_cost, Some(Decimal::new(25, 2)));
    reply
        .content
        .headers
        .insert("Cost".to_owned(), "2".to_owned());
    reply.set_response_cost();
    assert_eq!(reply.response_cost, Some(Decimal::from(2_i32)));
    reply.content.headers.clear();
    reply.set_response_cost();
    assert_eq!(reply.response_cost, None);
    reply
        .content
        .headers
        .insert(EDENAI_COST_HEADER.to_owned(), "free".to_owned());
    reply.set_response_cost();
    assert_eq!(reply.response_cost, None);
}
