#![cfg(test)]

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_openai::api::image_contracts::records::{ImageHeaders, ImageParams};
use betterlite_provider::api::image_contracts::generation::BaseImageGenerationConfig as _;
use rstest::rstest;
use tower::ServiceExt as _;

use super::super::generic::openrouter::OpenRouterGeneration;
use super::super::{RecordingClient, generate};
use super::{
    BTreeMap, IndexMap, Json, OPENAI_ANSWER, OPENAI_REPLY, answering, assert_field, body, calls,
    generated, loaded, parsed, reads, recorded, sized,
};
use super::{ImageCalls, ImageGenerationResult};
use crate::app::inference::chat_stream::tests::booted;
use crate::app::inference::router_completion::tests::install_router;

// the handler never asks the config for its params, since the route's mapper ran first; the config still answers LiteLLM's list and keeps what it is given
#[test]
fn openrouter_generation_config_answers_its_params() {
    let kept = Mutex::new(None);
    let config = OpenRouterGeneration {
        entry: None,
        auth: ImageHeaders::new(),
        kept: &kept,
        clock: || 7_u64,
    };
    let model = "google/gemini-2.5-flash-image";
    assert_eq!(
        config.get_supported_openai_params(model),
        ["size", "quality", "n"]
    );
    let given = ImageParams::from([(String::from("size"), Json::Text(String::from("1792x1024")))]);
    let mapped = ImageParams::from([(
        String::from("image_config"),
        body(r#"{"aspect_ratio":"16:9"}"#),
    )]);
    assert_eq!(
        config.map_openai_params(&given, mapped.clone(), model, false),
        mapped
    );
}

// a chat completion carrying one inline image and one link, with the image tokens and the cost OpenRouter reports
const OPENROUTER_REPLY: &str = r#"{"model":"google/gemini-2.5-flash-image","choices":[{"message":{"role":"assistant","content":"","images":[{"type":"image_url","image_url":{"url":"data:image/png;base64,QUJD"}},{"type":"image_url","image_url":{"url":"https://example.test/shore.png"}}]}}],"usage":{"prompt_tokens":12,"completion_tokens":1290,"total_tokens":1302,"completion_tokens_details":{"image_tokens":1290},"cost":0.0774}}"#;

async fn openrouter_answer(
    route: &ImageCalls,
    options: &ImageParams,
) -> (ImageGenerationResult, Json) {
    let client = RecordingClient::from(route);
    let deployment = route.executor.deployments.first().unwrap();
    let result = generate(route, deployment, "a lighthouse", options, &client)
        .await
        .unwrap();
    let record = client.record.lock().unwrap();
    let metadata = serde_json::to_value(&record.image).unwrap();
    (result, serde_json::from_value(metadata).unwrap())
}

// OpenRouterImageGenerationConfig posts one chat message to the base's /chat/completions, size and quality folded into image_config, and keeps the reported cost for the route
#[tokio::test]
async fn route_openrouter_generation_posts_the_chat_body() {
    let serving = answering(OPENROUTER_REPLY);
    let base = format!("http://{}/api/v1", serving.address);
    let model = "openrouter/google/gemini-2.5-flash-image";
    let config = loaded(model, Some(&base), Some("sk-OpenRouter"));
    let (mut route, reader) = recorded(&config, &[("OPENROUTER_API_KEY", "sk-Env")]);
    Arc::get_mut(&mut route.executor).expect("one owner").clock = || 1_700_000_000_u64;
    let mut optional = sized("1792x1024");
    optional.insert(String::from("quality"), Json::Text(String::from("high")));
    let (answer, metadata) = openrouter_answer(&route, &optional).await;
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /api/v1/chat/completions HTTP/1.1");
    assert_bearer(&sent.head, "sk-OpenRouter");
    assert_eq!(
        body(&sent.body),
        body(
            r#"{"model":"google/gemini-2.5-flash-image","messages":[{"role":"user","content":"a lighthouse"}],"n":1,"image_config":{"aspect_ratio":"16:9","image_size":"4K"}}"#
        )
    );
    assert_field(&answer.body, &["created"], "1700000000");
    assert_field(&answer.body, &["data", "0", "b64_json"], r#""QUJD""#);
    assert_field(
        &answer.body,
        &["data", "1", "url"],
        r#""https://example.test/shore.png""#,
    );
    assert_field(
        &answer.body,
        &["usage"],
        r#"{"input_tokens":12,"input_tokens_details":{"image_tokens":0,"text_tokens":12},"output_tokens":1290,"total_tokens":1302}"#,
    );
    assert_field(
        &metadata,
        &[],
        r#"{"additional_headers":{"llm_provider-x-litellm-response-cost":0.0774},"model":"google/gemini-2.5-flash-image","optional_params":{"n":1,"image_config":{"aspect_ratio":"16:9","image_size":"4K"}}}"#,
    );
    assert!(reads(&reader).is_empty());
}

const DROP_TEMPERATURE: &str = "additional_drop_params: [temperature]";
const DROP_TOP_P: &str = ", additional_drop_params: [top_p]";

#[rstest]
#[case::router(DROP_TEMPERATURE, "", "", Some("0.4"), false)]
#[case::router_drop("", DROP_TOP_P, "", None, true)]
#[case::drop_caller_value("", DROP_TOP_P, r#","top_p":0.6"#, None, true)]
#[case::replace_drop_list(DROP_TEMPERATURE, DROP_TOP_P, "", None, true)]
#[case::explicit_zero("", "", r#","top_p":0"#, Some("0"), true)]
#[case::caller(
    DROP_TEMPERATURE,
    DROP_TOP_P,
    r#","top_p":0.6,"additional_drop_params":[]"#,
    Some("0.6"),
    true
)]
#[tokio::test]
async fn generation_router_sampling(
    #[case] deployment: &str,
    #[case] policy: &str,
    #[case] caller: &str,
    #[case] expected: Option<&str>,
    #[case] keep_temperature: bool,
) {
    let fields = router_generation(deployment, &format!("top_p: 0.4{policy}"), caller).await;
    assert_eq!(fields.get("top_p"), expected.map(body).as_ref());
    let temperature = keep_temperature.then(|| body("0.25"));
    assert_eq!(fields.get("temperature"), temperature.as_ref());
}

const ROUTER_OPTIONS: &str = r#","image_config":{"aspect_ratio":"4:3"},"top_k":17,"stop_token_ids":[1,2],"return_token_ids":true"#;
const CALLER_OPTIONS: &str = r#","image_config":{"aspect_ratio":"3:2"},"top_k":0,"stop_token_ids":[3],"return_token_ids":false"#;

#[rstest]
#[case::inherited("", "", ROUTER_OPTIONS)]
#[case::null(
    "",
    r#","image_config":null,"top_k":null,"stop_token_ids":null,"return_token_ids":null"#,
    ROUTER_OPTIONS
)]
#[case::caller("", CALLER_OPTIONS, CALLER_OPTIONS)]
#[case::empty_stop_ids(
    "",
    r#","stop_token_ids":[],"return_token_ids":false"#,
    r#","image_config":{"aspect_ratio":"4:3"},"top_k":17,"return_token_ids":false"#
)]
#[case::router_drop(
    ", additional_drop_params: [image_config, top_k, stop_token_ids, return_token_ids]",
    "",
    ""
)]
#[case::caller_drop(
    "",
    r#","additional_drop_params":["top_k","stop_token_ids","return_token_ids"]"#,
    r#","image_config":{"aspect_ratio":"4:3"}"#
)]
#[case::keep_stop_ids(
    ", additional_drop_params: [return_token_ids]",
    "",
    r#","image_config":{"aspect_ratio":"4:3"},"top_k":17,"stop_token_ids":[1,2]"#
)]
#[tokio::test]
async fn generation_router_options(
    #[case] policy: &str,
    #[case] caller: &str,
    #[case] expected: &str,
) {
    let defaults = format!(
        "image_config: {{aspect_ratio: '4:3'}}, top_k: 17, provider: {{order: [google]}}, \
         stop_token_ids: [1, 2], return_token_ids: true, \
         token: private, session_token: private, access_token: private, access_token_ids: [9], \
         api_key: sk-router, azure_ad_token: private, Authorization: secret, \
         watsonx_region_name: west, prompt_cache_key: sunrise, \
         metadata: {{tag: internal}}, mock_response: hidden, num_retries: 2, \
         model_group: internal, Custom_LLM_Provider: test, \
         routing_strategy_args: {{ttl: 4}}, specific_deployment: true, \
         routing_decision: internal, router_settings_override: {{timeout: 1}}{policy}"
    );
    let fields = router_generation("", &defaults, caller).await;
    let wanted = format!(
        r#"{{"model":"google/gemini-2.5-flash-image","messages":[{{"role":"user","content":"paint"}}],"provider":{{"order":["google"]}},"prompt_cache_key":"sunrise","top_p":0.8,"temperature":0.25{expected}}}"#
    );
    assert_eq!(
        fields,
        serde_json::from_str::<ImageParams>(&wanted).unwrap()
    );
}

async fn router_generation(deployment: &str, defaults: &str, caller: &str) -> ImageParams {
    let serving = answering(OPENROUTER_REPLY);
    let yaml = format!(
        r#"model_list:
  - model_name: image-model
    litellm_params:
      model: openrouter/google/gemini-2.5-flash-image
      api_base: "http://{}/api/v1"
      api_key: dummy
      top_p: 0.8
      temperature: 0.25
      {deployment}
general_settings:
  master_key: sk-test
router_settings:
  num_retries: 0
  default_litellm_params: {{{defaults}}}
"#,
        serving.address
    );
    let (app, server) = booted(&yaml).await;
    assert!(install_router(&server, false));
    let payload = format!(r#"{{"model":"image-model","prompt":"paint"{caller}}}"#);
    let request = Request::post("/v1/images/generations")
        .header("authorization", "Bearer sk-test")
        .header("content-type", "application/json")
        .body(Body::from(payload))
        .unwrap();
    assert_eq!(app.oneshot(request).await.unwrap().status(), StatusCode::OK);
    let sent = serving.finish().unwrap();
    assert_bearer(&sent.head, "dummy");
    serde_json::from_str(&sent.body).unwrap()
}

// an unknown quality adds no image_size and a reply without usage reports no cost
#[tokio::test]
async fn route_openrouter_generation_without_usage_keeps_only_the_model() {
    let serving = answering(r#"{"choices":[{"message":{"images":[]}}]}"#);
    let base = format!("http://{}/api/v1/chat/completions", serving.address);
    let config = loaded(
        "openrouter/google/gemini-2.5-flash-image",
        Some(&base),
        Some("sk-OpenRouter"),
    );
    let (route, _reader) = recorded(&config, &[]);
    let optional = IndexMap::from([(String::from("quality"), Json::Text(String::from("ultra")))]);
    let (answer, metadata) = openrouter_answer(&route, &optional).await;
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /api/v1/chat/completions HTTP/1.1");
    assert_eq!(
        body(&sent.body),
        body(
            r#"{"model":"google/gemini-2.5-flash-image","messages":[{"role":"user","content":"a lighthouse"}]}"#
        )
    );
    assert_field(&answer.body, &["data"], "[]");
    assert_field(
        &metadata,
        &[],
        r#"{"model":"google/gemini-2.5-flash-image"}"#,
    );
}

// a clock past what a timestamp holds fails the generation instead of stamping a wrapped time
#[tokio::test]
async fn route_openrouter_generation_rejects_a_clock_past_the_timestamp_range() {
    let serving = answering(OPENROUTER_REPLY);
    let base = format!("http://{}/api/v1", serving.address);
    let config = loaded(
        "openrouter/google/gemini-2.5-flash-image",
        Some(&base),
        Some("sk-OpenRouter"),
    );
    let (mut route, _reader) = recorded(&config, &[]);
    Arc::get_mut(&mut route.executor).expect("one owner").clock = || u64::MAX;
    let Err(failure) = generated(&route, &IndexMap::new()).await else {
        panic!("the clock does not fit");
    };
    assert!(
        failure
            .message
            .contains("the clock's 18446744073709551615 seconds do not fit a timestamp"),
        "{}",
        failure.message
    );
    serving.finish().expect("the request");
}

fn assert_bearer(head: &str, expected: &str) {
    let values = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value.trim())
        .collect::<Vec<_>>();
    assert_eq!(values, [format!("Bearer {expected}")]);
}

// validate_environment takes the deployment's key, then litellm.api_key, then OPENROUTER_API_KEY, and sends Bearer None without any
#[rstest]
#[case::deployment("      api_key: sk-OpenRouter\n", "", &[("OPENROUTER_API_KEY", "sk-Env")][..], "sk-OpenRouter", &[][..])]
#[case::global("", "litellm_settings:\n  api_key: sk-Global\n", &[("OPENROUTER_API_KEY", "sk-Env")][..], "sk-Global", &[][..])]
#[case::environment("", "", &[("OPENROUTER_API_KEY", "sk-Env")][..], "sk-Env", &["OPENROUTER_API_KEY"][..])]
#[case::none("", "", &[][..], "None", &["OPENROUTER_API_KEY"][..])]
#[tokio::test]
async fn route_openrouter_generation_reads_the_key_chain(
    #[case] key_line: &str,
    #[case] settings: &str,
    #[case] answers: &[(&str, &str)],
    #[case] expected: &str,
    #[case] asked: &[&str],
) {
    let serving = answering(OPENROUTER_REPLY);
    let base = format!("http://{}/api/v1", serving.address);
    let config = parsed(&format!(
        "model_list:\n  - model_name: image-model\n    litellm_params:\n      model: openrouter/google/gemini-2.5-flash-image\n      api_base: \"{base}\"\n{key_line}{settings}"
    ));
    let (route, reader) = recorded(&config, answers);
    generated(&route, &IndexMap::new())
        .await
        .expect("the generation");
    let sent = serving.finish().expect("the request");
    assert_bearer(&sent.head, expected);
    assert_eq!(reads(&reader), asked);
}

#[tokio::test]
async fn fal_flux() {
    let serving = answering(r#"{"images":[{"url":"image","width":512}]}"#);
    let base = format!("http://{}", serving.address);
    let config = loaded("fal_ai/fal-ai/flux/dev", None, None);
    let (route, reader) = recorded(
        &config,
        &[("FAL_AI_API_KEY", "sk-fal"), ("FAL_AI_API_BASE", &base)],
    );
    let answer = generated(&route, &sized("1024x1024")).await.unwrap();
    let sent = serving.finish().unwrap();
    assert_eq!(sent.line, "POST /fal-ai/flux/dev HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: key sk-fal")
    );
    let request = body(&sent.body);
    assert_field(&request, &["prompt"], r#""a lighthouse""#);
    assert_field(&request, &["image_size"], r#""square_hd""#);
    assert_field(&request, &["num_images"], "1");
    assert_field(
        &answer.body,
        &["data", "0", "provider_specific_fields", "width"],
        "512",
    );
    assert_eq!(reads(&reader), ["FAL_AI_API_KEY", "FAL_AI_API_BASE"]);
}

// XInferenceImageGenerationConfig keeps n, size and response_format, then the OpenAI arm posts them with the deployment key
#[tokio::test]
async fn route_xinference_deployment_posts_the_mapped_body() {
    let serving = answering(OPENAI_REPLY);
    let base = format!("http://{}/v1", serving.address);
    let route = calls(
        &loaded("xinference/test-image", Some(&base), Some("sk-xinference")),
        BTreeMap::new(),
    );
    let mut optional = sized("512x512");
    optional.insert(
        String::from("response_format"),
        Json::Text(String::from("b64_json")),
    );
    let answer = generated(&route, &optional).await.expect("the generation");
    assert_eq!(answer.body, body(OPENAI_ANSWER));
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/images/generations HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer sk-xinference"),
        "{head}"
    );
    let request = body(&sent.body);
    assert_field(&request, &["model"], r#""test-image""#);
    assert_field(&request, &["prompt"], r#""a lighthouse""#);
    assert_field(&request, &["n"], "1");
    assert_field(&request, &["size"], r#""512x512""#);
    assert_field(&request, &["response_format"], r#""b64_json""#);
}

#[tokio::test]
async fn fal_imagen() {
    let serving = answering(r#"{"images":[{"url":"https://example.test/shore.png"}]}"#);
    let base = format!("http://{}", serving.address);
    let config = loaded("fal_ai/imagen4-recraft", Some(&base), Some("sk-explicit"));
    let (route, _reader) = recorded(
        &config,
        &[
            ("FAL_AI_API_BASE", &base),
            ("FAL_AI_API_KEY", "sk-explicit"),
        ],
    );
    let result = generated(&route, &sized("1024x1024")).await.unwrap();
    assert_field(
        &result.body,
        &["data", "0", "url"],
        r#""https://example.test/shore.png""#,
    );
    let sent = serving.finish().unwrap();
    assert_eq!(sent.line, "POST /fal-ai/imagen4/preview HTTP/1.1");
}
