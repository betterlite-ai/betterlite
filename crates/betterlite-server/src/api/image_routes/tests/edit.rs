use axum::Extension;
use axum::http::header::AUTHORIZATION;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply as http_reply;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_openai::api::image_contracts::records::ImageParams;
use rstest::rstest;

use super::super::{edit::routed_field, read};
use super::*;
use crate::app::inference::chat_stream::tests::booted;
use crate::routing::simple_shuffle::pick_deployment;

#[tokio::test]
async fn image_edit_form() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&plain_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    array_upload_form(&fixture, &listener).await;
    let single = [
        ("model", None, "gpt-image-1"),
        ("prompt", None, "paint"),
        ("image", Some("a.png"), "abc"),
    ];
    upload_form(&fixture, &listener, &single, &single_image_upload()).await;
    // a plain mask upload without the array spelling is one mask, not a conflict
    let masked = [
        ("model", None, "gpt-image-1"),
        ("prompt", None, "paint"),
        ("image", Some("a.png"), "abc"),
        ("mask", Some("m.png"), "ghi"),
    ];
    let masked_uploads = [
        (
            String::from("image[]"),
            String::from("image.png"),
            b"abc".to_vec(),
        ),
        (
            String::from("mask"),
            String::from("mask.png"),
            b"ghi".to_vec(),
        ),
    ];
    upload_form(&fixture, &listener, &masked, &masked_uploads).await;
    missing_image_form(&fixture, &listener).await;
}

async fn array_upload_form(fixture: &Fixture, listener: &TcpListener) {
    let parts = [
        ("image[]", Some("a.png"), "abc"),
        ("image[]", Some("b.png"), "def"),
        ("mask[]", Some("m.png"), "ghi"),
        ("mask[]", Some("n.png"), "jkl"),
        ("model", None, "gpt-image-1"),
        ("n", None, "2"),
    ];
    let (served, answered) = exchange(
        fixture,
        listener,
        edit_request("/v1/images/edits", &parts),
        (200, ANSWER),
    )
    .await;
    assert_eq!(answered.status, 200);
    let records = fixture.edit.records();
    let record = records.last().expect("one pre-call");
    assert_eq!(record.route, "image_edit");
    assert_eq!(record.data.get("n").and_then(JsonValue::as_i64), Some(2));
    assert_eq!(record.data.get("prompt"), Some(&JsonValue::Null));
    assert!(!record.data.contains_key("image"));
    assert!(!record.data.contains_key("image[]"));
    assert!(!record.data.contains_key("mask"));
    assert!(!record.data.contains_key("mask[]"));
    let form = form_of(&served.expect("one provider call"));
    assert_eq!(field_text(&form, "model").as_deref(), Some("gpt-image-1"));
    assert_eq!(field_text(&form, "n").as_deref(), Some("2"));
    assert_eq!(field_text(&form, "prompt"), None);
    assert_eq!(uploads_of(&form), array_uploads());
}

fn array_uploads() -> Vec<(String, String, Vec<u8>)> {
    vec![
        (
            String::from("image[]"),
            String::from("image.png"),
            b"abc".to_vec(),
        ),
        (
            String::from("image[]"),
            String::from("image.png"),
            b"def".to_vec(),
        ),
        (
            String::from("mask"),
            String::from("mask.png"),
            b"ghi".to_vec(),
        ),
    ]
}

async fn upload_form(
    fixture: &Fixture,
    listener: &TcpListener,
    parts: &[(&str, Option<&str>, &str)],
    expected: &[(String, String, Vec<u8>)],
) {
    let (served, answered) = exchange(
        fixture,
        listener,
        edit_request("/v1/images/edits", parts),
        (200, ANSWER),
    )
    .await;
    assert_eq!(answered.status, 200);
    let form = form_of(&served.expect("one provider call"));
    assert_eq!(field_text(&form, "prompt").as_deref(), Some("paint"));
    assert_eq!(uploads_of(&form), expected);
}

fn single_image_upload() -> Vec<(String, String, Vec<u8>)> {
    vec![(
        String::from("image[]"),
        String::from("image.png"),
        b"abc".to_vec(),
    )]
}

async fn missing_image_form(fixture: &Fixture, listener: &TcpListener) {
    // no route-level 422 for a missing image: litellm.aimage_edit requires one, so its own validation fails with the internal error envelope and no provider call
    let before = fixture.edit.records().len();
    let parts = [("model", None, "gpt-image-1"), ("prompt", None, "paint")];
    let (served, answered) = exchange(
        fixture,
        listener,
        edit_request("/v1/images/edits", &parts),
        (200, ANSWER),
    )
    .await;
    assert_eq!(answered.status, 500);
    assert_eq!(error_field(&answered, "type"), "internal_server_error");
    assert_eq!(error_field(&answered, "param"), JsonValue::Null);
    assert_eq!(error_field(&answered, "code"), "500");
    assert_eq!(
        error_field(&answered, "message"),
        "aimage_edit() missing 1 required positional argument: 'image'"
    );
    assert!(served.is_none());
    assert_eq!(fixture.edit.records().len(), before.saturating_add(1));
}

#[tokio::test]
async fn edit_reply_that_is_not_json_keeps_its_text() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&config_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    let request = edit_request(
        "/v1/images/edits",
        &[
            ("model", None, "gpt-image-1"),
            ("prompt", None, "paint"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, "not json")),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    // a 200 that is not JSON becomes litellm.aimage_edit's own openai error, and its raw body is the message
    assert_eq!(answered.status, 500);
    assert_eq!(error_field(&answered, "type"), "internal_server_error");
    assert_eq!(error_field(&answered, "code"), "500");
    assert_eq!(error_field(&answered, "message"), "not json");
    assert!(served.is_some());
}

#[tokio::test]
async fn edit_discards_forged_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = load(&plain_source(&format!(
        "http://{}",
        listener.local_addr().unwrap()
    )));
    let fixture = Fixture::new(&config, executor(&config));
    let parts = [
        ("model", None, "gpt-image-1"),
        ("prompt", None, "paint"),
        ("image", Some("a.png"), "abc"),
    ];
    let request = edit_request("/v1/images/edits", &parts);
    // The OpenAI SDK preserves unknown fields, so even a valid image reply can include a forged header map.
    let forged = r#"{"created":1,"data":[{"b64_json":"YQ=="}],"provider_note":"kept","_hidden_params":{"additional_headers":{"llm_provider-x-litellm-response-cost":42,"x-forged":"injected"}}}"#;
    let (sent, edited) = exchange(&fixture, &listener, request, (200, forged)).await;
    assert!(sent.is_some());
    assert_eq!(edited.status, 200);
    let body = edited.body.unwrap();
    assert_eq!(body["data"][0]["b64_json"], "YQ==");
    assert_eq!(body["provider_note"], "kept");
    assert!(body.get("_hidden_params").is_none());
    assert!(!edited.headers.contains_key("x-forged"));
    assert!(
        !edited
            .headers
            .contains_key("llm_provider-x-litellm-response-cost")
    );
    assert!(!edited.headers.contains_key("x-litellm-response-cost"));
}

// an OpenRouter chat reply with one inline image and the cost OpenRouter reports
const OPENROUTER_REPLY: &str = r#"{"model":"google/gemini-2.5-flash-image","choices":[{"message":{"images":[{"image_url":{"url":"data:image/png;base64,QUJD"}}]}}],"usage":{"prompt_tokens":20,"total_tokens":1310,"completion_tokens_details":{"image_tokens":1290},"prompt_tokens_details":{"image_tokens":8},"cost":0.0774}}"#;

const HEADER_PRICED: &str = r#"{"choices":[{"message":{"images":[{"image_url":{"url":"data:image/png;base64,QUJD"}}]}}],"usage":{"prompt_tokens":20,"total_tokens":1310,"completion_tokens_details":{"image_tokens":1290}}}"#;

fn openrouter_provider() -> Serving {
    let headers = [("content-type", "application/json")];
    let reply = http_reply("200 OK", &headers, OPENROUTER_REPLY);
    serve(reply, Duration::ZERO).unwrap()
}

fn openrouter_edit(base: &str) -> (Fixture, Request<Body>) {
    let config = load(&format!(
        "model_list:\n  - model_name: openrouter-image\n    litellm_params:\n      model: openrouter/google/gemini-2.5-flash-image\n      api_base: \"{base}/api/v1\"\n      api_key: sk-upstream\ngeneral_settings:\n  master_key: sk-test\n"
    ));
    let fixture = Fixture::new(&config, executor(&config));

    let parts = [
        ("model", None, "openrouter-image"),
        ("prompt", None, "paint"),
        ("image", Some("a.png"), "abc"),
    ];
    let request = edit_request("/v1/images/edits", &parts);
    (fixture, request)
}

#[rstest]
#[case::header_only(HEADER_PRICED, "0.25", Some("0.25"), "0.25")]
#[case::exponent(HEADER_PRICED, "25e-2", Some("0.25"), "25e-2")]
#[case::zero(HEADER_PRICED, "0", Some("0.0"), "0")]
#[case::invalid(HEADER_PRICED, "unknown", None, "unknown")]
#[case::usage_wins(OPENROUTER_REPLY, "0.25", Some("0.0774"), "0.0774")]
#[tokio::test]
async fn edit_provider_headers(
    #[case] reply: &str,
    #[case] price: &str,
    #[case] gateway_cost: Option<&str>,
    #[case] provider_cost: &str,
) {
    let headers = [
        ("content-type", "application/json"),
        ("x-ratelimit-remaining-requests", "9"),
        ("x-litellm-response-cost", price),
    ];
    let serving = serve(http_reply("200 OK", &headers, reply), Duration::ZERO).unwrap();
    let (fixture, request) = openrouter_edit(&format!("http://{}", serving.address));
    let edited = answer(fixture.router.oneshot(request).await.unwrap()).await;
    serving.finish().unwrap();
    assert_eq!(edited.status, 200);
    assert_public_image(&edited);
    assert_eq!(edited.headers["x-ratelimit-remaining-requests"], "9");
    assert_eq!(
        edited.headers["llm_provider-x-ratelimit-remaining-requests"],
        "9"
    );
    assert_eq!(
        edited.headers["llm_provider-x-litellm-response-cost"],
        provider_cost
    );
    assert_eq!(
        header_of(&edited.headers, "x-litellm-response-cost").as_deref(),
        gateway_cost
    );
}

fn defaults_request(edit: bool, count: Option<u32>) -> Request<Body> {
    if edit {
        let mut parts = vec![
            ("model", None, "openrouter-image"),
            ("prompt", None, "paint"),
            ("quality", None, "high"),
            ("size", None, "1792x1024"),
            ("response_format", None, "url"),
            ("image", Some("a.png"), "abc"),
        ];
        let text = count.map(|value| value.to_string());
        if let Some(value) = text.as_deref() {
            parts.push(("n", None, value));
        }
        return edit_request("/v1/images/edits", &parts);
    }
    let field = count.map_or_else(String::new, |value| format!(r#","n":{value}"#));
    let body = format!(
        r#"{{"model":"openrouter-image","prompt":"paint","quality":"high","size":"1792x1024","response_format":"url"{field}}}"#
    );
    generation_request("/v1/images/generations", &body)
}

#[rstest]
#[case::generation_default(false, None, 2, HEADER_PRICED, "0.25")]
#[case::generation_override(false, Some(1), 1, OPENROUTER_REPLY, "0.0774")]
#[case::edit_default(true, None, 2, HEADER_PRICED, "0.25")]
#[case::edit_override(true, Some(1), 1, OPENROUTER_REPLY, "0.0774")]
#[tokio::test]
async fn openrouter_deployment_options(
    #[case] edit: bool,
    #[case] count: Option<u32>,
    #[case] expected: u32,
    #[case] reply: &str,
    #[case] price: &str,
) {
    let headers = [
        ("content-type", "application/json"),
        ("x-litellm-response-cost", "0.25"),
    ];
    let serving = serve(http_reply("200 OK", &headers, reply), Duration::ZERO).unwrap();
    let base = format!("http://{}/gateway", serving.address);
    let config = load(&format!(
        "model_list:\n  - model_name: openrouter-image\n    litellm_params:\n      model: openrouter/google/gemini-2.5-flash-image\n      api_base: \"{base}?route=/chat/completions\"\n      api_key: sk-upstream\n      \"n\": 2\n      drop_params: true\n      additional_drop_params: [quality]\ngeneral_settings:\n  master_key: sk-test\nrouter_settings:\n  num_retries: 0\n"
    ));
    let fixture = Fixture::new(&config, executor(&config));
    let request = defaults_request(edit, count);
    let answered = answer(fixture.router.oneshot(request).await.unwrap()).await;
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    let sent = serving.finish().unwrap();
    assert_eq!(sent.line, "POST /gateway?route=/chat/completions HTTP/1.1");
    let body = serde_json::from_str::<JsonMap>(&sent.body).unwrap();
    assert_eq!(body["n"], expected);
    assert_eq!(body["image_config"]["aspect_ratio"], "16:9");
    assert!(body["image_config"].get("image_size").is_none());
    assert!(!body.contains_key("response_format"));
    assert_eq!(answered.headers["x-litellm-model-api-base"], base.as_str());
    assert_public_image(&answered);
    assert_openrouter_headers(&answered.headers, edit, price);
}

fn assert_openrouter_headers(headers: &HeaderMap, edit: bool, price: &str) {
    assert_eq!(headers["x-litellm-response-cost"], price);
    if edit {
        assert_eq!(
            headers["x-litellm-model-name"],
            "openrouter/google/gemini-2.5-flash-image"
        );
        assert_eq!(headers["x-litellm-model-group"], "openrouter-image");
        assert_eq!(headers["x-litellm-attempted-retries"], "0");
        assert_eq!(headers["x-litellm-attempted-fallbacks"], "0");
    } else {
        assert!(!headers.contains_key("llm_provider-x-litellm-response-cost"));
    }
}

const INFO_PRICE: (&str, &str) = ("", ", output_cost_per_image: 0.16");
const PARAM_PRICE: (&str, &str) = (", output_cost_per_image: 0.16", "");
const PIXEL_PRICE: (&str, &str) = (", input_cost_per_pixel: 0.000001", "");

async fn image_proxy(base: &str, defaults: (&str, &str)) -> Router {
    let (params, info) = defaults;
    let yaml = format!(
        r#"model_list:
  - model_name: other-image
    litellm_params: {{model: openrouter/google/gemini-2.5-flash-image, api_base: "{base}", api_key: sk-other, output_cost_per_image: 0.53}}
    model_info: {{id: other}}
  - model_name: openrouter-image
    litellm_params: {{model: openrouter/google/gemini-2.5-flash-image, api_base: "{base}", api_key: sk-upstream{params}}}
    model_info: {{id: selected{info}}}
general_settings: {{master_key: sk-test}}
router_settings: {{num_retries: 0}}
"#
    );
    let (app, _server) = booted(&yaml).await;
    app
}

fn image_request(edit: bool, options: &[(&str, &str)]) -> Request<Body> {
    let request = if edit {
        let mut parts = vec![
            ("model", None, "openrouter-image"),
            ("prompt", None, "paint"),
            ("image", Some("a.png"), "abc"),
        ];
        parts.extend(options.iter().map(|&(name, value)| (name, None, value)));
        edit_request("/v1/images/edits", &parts)
    } else {
        let mut body = BTreeMap::from([("model", "openrouter-image"), ("prompt", "paint")]);
        body.extend(options.iter().copied());
        generation_request(
            "/v1/images/generations",
            &serde_json::to_string(&body).unwrap(),
        )
    };
    authenticated(request)
}

fn authenticated(mut request: Request<Body>) -> Request<Body> {
    request
        .headers_mut()
        .insert(AUTHORIZATION, HeaderValue::from_static("Bearer sk-test"));
    request
}

const TWO_IMAGES: &str = r#"{"choices":[{"message":{"images":[
    {"image_url":{"url":"data:image/png;base64,QUJD"}},
    {"image_url":{"url":"https://images.example.test/second.png"}}
]}}]}"#;

#[rstest]
#[case::generation(false, INFO_PRICE, HEADER_PRICED, "0.16")]
#[case::edit(true, INFO_PRICE, HEADER_PRICED, "0.16")]
#[case::generation_params(false, PARAM_PRICE, HEADER_PRICED, "0.16")]
#[case::edit_params(true, PARAM_PRICE, HEADER_PRICED, "0.16")]
#[case::generation_pixels(false, PIXEL_PRICE, HEADER_PRICED, "1.048576")]
#[case::edit_pixels(true, PIXEL_PRICE, HEADER_PRICED, "1.048576")]
#[case::returned_count(false, INFO_PRICE, TWO_IMAGES, "0.32")]
#[case::provider_price(true, INFO_PRICE, OPENROUTER_REPLY, "0.0774")]
#[tokio::test]
async fn unpriced_image_uses_model_rate(
    #[case] edit: bool,
    #[case] defaults: (&str, &str),
    #[case] body: &str,
    #[case] price: &str,
) {
    let headers = [("content-type", "application/json")];
    let reply = http_reply("200 OK", &headers, body);
    let serving = serve(reply, Duration::ZERO).unwrap();
    let base = format!("http://{}/api/v1", serving.address);
    let router = image_proxy(&base, defaults).await;
    let request = image_request(edit, &[("size", "512x512"), ("quality", "high")]);
    let answered = answer(router.oneshot(request).await.unwrap()).await;
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    serving.finish().unwrap();
    assert_eq!(answered.headers["x-litellm-model-id"], "selected");
    assert_eq!(answered.headers["x-litellm-response-cost"], price);
    assert_public_image(&answered);
}

#[rstest]
#[case::generation_defaults(false, &[], "16:9", "2K")]
#[case::edit_defaults(true, &[], "16:9", "2K")]
#[case::generation_override(false, &[("size", "1024x1536"), ("quality", "high")], "2:3", "4K")]
#[case::edit_override(true, &[("size", "1024x1536"), ("quality", "high")], "2:3", "4K")]
#[tokio::test]
async fn image_config_defaults(
    #[case] edit: bool,
    #[case] options: &[(&str, &str)],
    #[case] aspect: &str,
    #[case] resolution: &str,
) {
    let serving = openrouter_provider();
    let base = format!("http://{}/api/v1", serving.address);
    let router = image_proxy(&base, (", size: 1792x1024, quality: medium", "")).await;
    let answered = answer(router.oneshot(image_request(edit, options)).await.unwrap()).await;
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    let sent = serving.finish().unwrap();
    let body = serde_json::from_str::<JsonMap>(&sent.body).unwrap();
    assert_eq!(body["image_config"]["aspect_ratio"], aspect);
    assert_eq!(body["image_config"]["image_size"], resolution);
    assert!(!body.contains_key("quality"));
    assert!(!body.contains_key("size"));
}

#[rstest]
#[case::generation(false, ", response_format: url")]
#[case::edit(true, ", response_format: url")]
#[case::tools(false, ", tools: [{type: web_search}]")]
#[case::search(false, ", web_search_options: {search_context_size: low}")]
#[case::style(false, ", style: vivid")]
#[case::config(false, ", imageConfig: {aspectRatio: '1:1'}")]
#[case::edit_config(true, ", imageConfig: {aspectRatio: '1:1'}")]
#[tokio::test]
async fn unsupported_image_default(#[case] edit: bool, #[case] defaults: &str) {
    let router = image_proxy("http://127.0.0.1:1", (defaults, "")).await;
    let request = image_request(edit, &[]);
    let answered = answer(router.oneshot(request).await.unwrap()).await;
    assert_eq!(answered.status, 400, "{:?}", answered.body);
    assert_eq!(error_field(&answered, "type"), "invalid_request_error");
}

#[rstest]
#[case::tools("tools", "[{type: web_search}]")]
#[case::search("web_search_options", "{search_context_size: low}")]
#[case::style("style", "vivid")]
#[case::image_config("imageConfig", "{aspectRatio: '1:1'}")]
#[tokio::test]
async fn generation_drops_defaults(#[case] key: &str, #[case] value: &str) {
    let defaults = format!(", drop_params: true, {key}: {value}");
    let serving = openrouter_provider();
    let router = image_proxy(&format!("http://{}", serving.address), (&defaults, "")).await;
    let response = router.oneshot(image_request(false, &[])).await.unwrap();
    let answered = answer(response).await;
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    let sent = serving.finish().unwrap();
    let body = serde_json::from_str::<JsonMap>(&sent.body).unwrap();
    assert_eq!(body["messages"][0]["content"], "paint");
    assert!(!body.contains_key(key), "{key} in {body:?}");
}

#[rstest]
#[case::configured("", "", [Some("41"), Some("0.25"), Some("0.8"), Some("0.1"), Some("0.15")])]
#[case::caller_wins(
    "",
    r#","seed":17,"temperature":0.5,"top_p":0.6,"presence_penalty":0,"frequency_penalty":-0.2"#,
    [Some("17"), Some("0.5"), Some("0.6"), Some("0"), Some("-0.2")]
)]
#[case::drop_defaults(
    ", additional_drop_params: [seed, top_p, presence_penalty]",
    "",
    [None, Some("0.25"), None, None, Some("0.15")]
)]
#[case::drop_overrides(
    ", additional_drop_params: [temperature, frequency_penalty]",
    r#","temperature":0.5,"frequency_penalty":0.3"#,
    [Some("41"), None, Some("0.8"), Some("0.1"), None]
)]
#[tokio::test]
async fn generation_sampling_defaults(
    #[case] policy: &str,
    #[case] caller: &str,
    #[case] expected: [Option<&str>; 5],
) {
    let serving = openrouter_provider();
    let base = format!("http://{}/api/v1", serving.address);
    let params = format!(
        ", seed: 41, temperature: 0.25, top_p: 0.8, presence_penalty: 0.1, frequency_penalty: 0.15{policy}"
    );
    let router = image_proxy(&base, (&params, "")).await;
    let payload = format!(r#"{{"model":"openrouter-image","prompt":"paint"{caller}}}"#);
    let request = authenticated(generation_request("/v1/images/generations", &payload));
    let answered = answer(router.oneshot(request).await.unwrap()).await;
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    let sent = serving.finish().unwrap();
    let body = serde_json::from_str::<JsonMap>(&sent.body).unwrap();
    let names = [
        "seed",
        "temperature",
        "top_p",
        "presence_penalty",
        "frequency_penalty",
    ];
    let actual = names.map(|name| body.get(name).map(JsonValue::to_string));
    assert_eq!(actual.each_ref().map(Option::as_deref), expected);
}

#[rstest]
#[case::generation(false, "")]
#[case::configured_auth(false, ", Authorization: private-marker")]
#[case::mixed_case(false, ", aUtHoRiZaTiOn: private-marker")]
#[case::edit(true, "")]
#[tokio::test]
async fn edit_deployment_headers(#[case] edit: bool, #[case] credential: &str) {
    let serving = openrouter_provider();
    let base = format!("http://{}/api/v1", serving.address);
    let headers = format!(
        ", headers: {{X-Source: Primary, X-Title: Original}}, extra_headers: {{X-Title: Override, X-View: Custom{credential}}}"
    );
    let router = image_proxy(&base, (&headers, "")).await;
    let answered = answer(router.oneshot(image_request(edit, &[])).await.unwrap()).await;
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    let sent = serving.finish().unwrap();
    let values = captured_headers(&sent.head);
    if edit {
        assert_eq!(values["x-source"], "Primary");
    } else {
        assert!(!sent.body.contains("private-marker"));
        assert!(!sent.head.contains("private-marker"));
        let body = serde_json::from_str::<JsonMap>(&sent.body).unwrap();
        let extra = &body["extra_headers"];
        assert_eq!(extra.as_object().unwrap().len(), 2);
        assert_eq!(extra["X-Title"], "Override");
        assert_eq!(extra["X-View"], "Custom");
    }
    assert_eq!(values["authorization"], "Bearer sk-upstream");
    assert!(!sent.body.contains("sk-upstream"));
    assert_eq!(values["x-title"], "Override");
    assert_eq!(values["x-view"], "Custom");
}

fn captured_headers(head: &str) -> BTreeMap<String, &str> {
    head.lines()
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.to_ascii_lowercase(), value.trim()))
        .collect()
}

async fn fallback_proxy(base: &str, alternate: &str, info: &str, target: &str) -> Router {
    let yaml = format!(
        r#"model_list:
  - model_name: openrouter-image
    litellm_params: {{model: openrouter/google/primary, api_base: "{base}/primary", api_key: first, "n": 3, additional_drop_params: [mask], output_cost_per_image: 0.61}}
  - model_name: alternate
    litellm_params: {{model: {alternate}, api_base: "{base}/alternate", api_key: second, output_cost_per_image: 0.19}}
    model_info: {{id: alternate-id{info}}}
general_settings: {{master_key: sk-test}}
router_settings:
  num_retries: 0
  fallbacks: [{{openrouter-image: [{target}]}}]
"#
    );
    routed_proxy(&yaml).await
}

async fn routed_proxy(yaml: &str) -> Router {
    let (app, server) = booted(yaml).await;
    // The in-memory server leaves the production startup router slot empty.
    let setup = RouterConstruction::read(&server.shared.secrets, &server.shared.environment).await;
    assert!(
        server
            .shared
            .router
            .install_from_config(&server.config, false, setup)
            .unwrap()
    );
    app
}

#[tokio::test]
async fn edit_preserves_413() {
    let body = r#"{"error":{"message":"Request too large","code":413}}"#;
    let reply = http_reply(
        "413 Payload Too Large",
        &[("content-type", "application/json")],
        body,
    );
    let serving = serve(reply, Duration::ZERO).unwrap();
    let yaml = format!(
        r#"model_list:
  - model_name: openrouter-image
    litellm_params: {{model: openrouter/google/primary, api_base: "http://{}", api_key: first}}
general_settings: {{master_key: sk-test}}
router_settings: {{num_retries: 0}}
"#,
        serving.address
    );
    let app = routed_proxy(&yaml).await;
    let answered = answer(app.oneshot(image_request(true, &[])).await.unwrap()).await;
    serving.finish().unwrap();
    assert_envelope(&answered, (413, "invalid_request_error"));
    let envelope = answered.body.unwrap();
    assert_eq!(envelope["error"].as_object().unwrap().len(), 4);
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Request too large")
    );
}

#[rstest]
#[case::plain("openrouter/google/alternate", "alternate", None)]
#[case::overrides(
    r#"openrouter/google/alternate, quality: medium, "n": 4"#,
    r#"{model: alternate, quality: high, "n": 2}"#,
    Some(2)
)]
#[tokio::test]
async fn edit_fallback_after_503(
    #[case] model: &str,
    #[case] target: &str,
    #[case] count: Option<u64>,
) {
    let headers = [("content-type", "application/json")];
    let failure = r#"{"error":{"message":"unavailable","code":503}}"#;
    let serving = serve_each(vec![
        http_reply("503 Service Unavailable", &headers, failure),
        http_reply("200 OK", &headers, HEADER_PRICED),
    ])
    .unwrap();
    let app = fallback_proxy(&format!("http://{}", serving.address), model, "", target).await;
    let response = app
        .oneshot(image_request(true, &[("quality", "low")]))
        .await
        .unwrap();
    let answered = answer(response).await;
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    let sent = serving.finish().unwrap();
    assert_eq!(sent[0].line, "POST /primary/chat/completions HTTP/1.1");
    assert_eq!(sent[1].line, "POST /alternate/chat/completions HTTP/1.1");
    let primary = serde_json::from_str::<JsonMap>(&sent[0].body).unwrap();
    let alternate = serde_json::from_str::<JsonMap>(&sent[1].body).unwrap();
    assert_eq!(primary["n"], 3);
    assert_eq!(primary["image_config"]["image_size"], "1K");
    assert_eq!(alternate.get("n").and_then(JsonValue::as_u64), count);
    assert_eq!(
        alternate["image_config"]["image_size"],
        if count.is_some() { "4K" } else { "1K" }
    );
    assert_eq!(primary["messages"], alternate["messages"]);
    assert_public_image(&answered);
    assert_fallback_headers(&answered.headers, "openrouter/google/alternate", "0.19");
}

fn assert_fallback_headers(result: &HeaderMap, model: &str, cost: &str) {
    assert_eq!(result["x-litellm-attempted-retries"], "0");
    assert_eq!(result["x-litellm-attempted-fallbacks"], "1");
    assert_eq!(result["x-litellm-model-id"], "alternate-id");
    assert_eq!(result["x-litellm-model-name"], model);
    assert_eq!(result["x-litellm-model-group"], "alternate");
    assert_eq!(result["x-litellm-response-cost"], cost);
}

const GEMINI_MODEL: &str = "gemini/gemini-2.5-flash-image";
const GEMINI_USAGE: &str =
    r#","usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"totalTokenCount":5}"#;
const INPUT_RATE: &str = ", input_cost_per_token: 0.01";
const OUTPUT_RATES: &str = ", output_cost_per_token: 0.02, output_cost_per_image_token: 0.02";

#[rstest]
#[case::prompt("prompt", true)]
#[case::option("quality", true)]
#[case::headers("extra_headers", true)]
#[case::drop("additional_drop_params", true)]
#[case::secret("api_key", false)]
#[case::deployment("model_info", false)]
fn edit_router_fields(#[case] key: &str, #[case] routed: bool) {
    assert_eq!(routed_field(key), routed);
}

#[rstest]
#[case::studio_edit(GEMINI_MODEL, true, Some("1024x1024"))]
#[case::studio_generation(GEMINI_MODEL, false, None)]
#[case::other_edit("openai/gpt-image-1", true, None)]
#[tokio::test]
async fn defaults_by_provider(#[case] model: &str, #[case] edit: bool, #[case] size: Option<&str>) {
    let config = load(&format!(
        r#"model_list:
  - model_name: openrouter-image
    litellm_params: {{model: {model}, api_base: "http://127.0.0.1:1", api_key: dummy, size: 1024x1024}}
"#
    ));
    let calls = executor(&config);
    let row = pick_deployment(&calls, "openrouter-image").unwrap();
    let request = image_request(edit, &[]);
    let incoming = read(None, Extension(TaskTracker::new()), request, 10_000)
        .await
        .unwrap();
    let mut options = ImageParams::new();
    incoming.apply_defaults(row, &mut options, edit).unwrap();
    let expected = size.map(|value| Json::Text(value.to_owned()));
    assert_eq!(options.get("size"), expected.as_ref());
}

fn gemini_replies(usage: &str, price: Option<&str>) -> Vec<Vec<u8>> {
    let mut headers = vec![("content-type", "application/json")];
    let failure = r#"{"error":{"message":"unavailable","code":503}}"#;
    let first = http_reply("503 Service Unavailable", &headers, failure);
    if let Some(value) = price {
        headers.push(("x-litellm-response-cost", value));
        headers.push(("x-ratelimit-remaining-requests", "17"));
    }
    let candidates = r#"[{"content":{"parts":[{"inlineData":{"data":"QUJD"}}]}}]"#;
    let image = format!(r#"{{"candidates":{candidates}{usage}}}"#);
    vec![first, http_reply("200 OK", &headers, &image)]
}

#[rstest]
#[case::flat("", "", "", None, "0.19")]
#[case::reported("", "", "", Some("0.27"), "0.27")]
#[case::model_info(OUTPUT_RATES, INPUT_RATE, GEMINI_USAGE, None, "0.07")]
#[case::params_win(
    ", input_cost_per_token: 0.03, output_cost_per_token: 0.02, output_cost_per_image_token: 0.02",
    INPUT_RATE,
    GEMINI_USAGE,
    None,
    "0.13"
)]
#[tokio::test]
async fn edit_gemini_fallback(
    #[case] prices: &str,
    #[case] info: &str,
    #[case] usage: &str,
    #[case] reported: Option<&str>,
    #[case] cost: &str,
) {
    let serving = serve_each(gemini_replies(usage, reported)).unwrap();
    let base = format!("http://{}", serving.address);
    let deployment = format!("{GEMINI_MODEL}{prices}");
    let app = fallback_proxy(&base, &deployment, info, "alternate").await;
    let answered = answer(app.oneshot(image_request(true, &[])).await.unwrap()).await;
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    let calls = serving.finish().unwrap();
    assert_eq!(
        calls[1].line,
        "POST /alternate/models/gemini-2.5-flash-image:generateContent HTTP/1.1"
    );
    assert_public_image(&answered);
    assert_fallback_headers(&answered.headers, GEMINI_MODEL, cost);
    if let Some(price) = reported {
        assert_eq!(answered.headers["x-ratelimit-remaining-requests"], "17");
        assert_eq!(
            answered.headers["llm_provider-x-litellm-response-cost"],
            price
        );
    }
}

#[rstest]
#[case::reject("drop_params: false", false)]
#[case::unrelated("additional_drop_params: [quality]", false)]
#[case::drop("drop_params: true", true)]
#[case::drop_named("additional_drop_params: [mask]", true)]
#[tokio::test]
async fn gemini_fallback_mask(#[case] policy: &str, #[case] dropped: bool) {
    let serving = serve_each(gemini_replies("", None)).unwrap();
    let base = format!("http://{}", serving.address);
    let deployment = format!("{GEMINI_MODEL}, {policy}");
    let app = fallback_proxy(&base, &deployment, "", "alternate").await;
    let parts = [
        ("model", None, "openrouter-image"),
        ("prompt", None, "paint"),
        ("image", Some("a.png"), "abc"),
        ("mask", Some("m.png"), "ghi"),
    ];
    let request = authenticated(edit_request("/v1/images/edits", &parts));
    let answered = answer(app.oneshot(request).await.unwrap()).await;
    let result = serving.finish();
    if !dropped {
        assert_envelope(&answered, (503, "internal_server_error"));
        assert!(matches!(result, Err(FixtureError::NoRequest)));
        return;
    }
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    let calls = result.unwrap();
    let body = serde_json::from_str::<JsonMap>(&calls[1].body).unwrap();
    let sent = body["contents"][0]["parts"].as_array().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["inlineData"]["data"], "YWJj");
    assert!(!body.contains_key("mask"));
}

#[rstest]
#[case::reject("quality: high, drop_params: false", None)]
#[case::drop("quality: high, drop_params: true", Some("Original"))]
#[case::drop_named("quality: high, additional_drop_params: [quality]", Some("Original"))]
#[case::headers("extra_headers: {X-Title: Override}", Some("Override"))]
#[tokio::test]
async fn gemini_fallback_options(#[case] options: &str, #[case] title: Option<&str>) {
    let serving = serve_each(gemini_replies("", None)).unwrap();
    let base = format!("http://{}", serving.address);
    let target = format!("{{model: alternate, size: 1024x1024, {options}}}");
    let deployment = format!("{GEMINI_MODEL}, headers: {{X-Source: Backup, X-Title: Original}}");
    let app = fallback_proxy(&base, &deployment, "", &target).await;
    let answered = answer(app.oneshot(image_request(true, &[])).await.unwrap()).await;
    let result = serving.finish();
    let Some(expected) = title else {
        assert_envelope(&answered, (503, "internal_server_error"));
        assert!(matches!(result, Err(FixtureError::NoRequest)));
        return;
    };
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    let calls = result.unwrap();
    let headers = captured_headers(&calls[1].head);
    assert_eq!(headers["x-source"], "Backup");
    assert_eq!(headers["x-title"], expected);
    assert!(!calls[1].body.contains("quality"));
    let body = serde_json::from_str::<JsonMap>(&calls[1].body).unwrap();
    assert_eq!(
        body["generationConfig"]["imageConfig"]["aspectRatio"],
        "1:1"
    );
}

// an edit spreads the provider's additional_headers into its response headers, a generation answers only the cost they report, and neither body keeps _hidden_params
#[tokio::test]
async fn openrouter_cost_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let (fixture, request) = openrouter_edit(&base);
    let (served, edited) = exchange(&fixture, &listener, request, (200, OPENROUTER_REPLY)).await;
    assert_eq!(edited.status, 200);
    let captured = served.expect("one provider call");
    assert!(
        captured.head.starts_with("post /api/v1/chat/completions "),
        "{}",
        captured.head
    );
    assert_eq!(
        head_value(&captured.head, "authorization"),
        "bearer sk-upstream"
    );
    let sent = json_of(&captured);
    assert_eq!(sent["messages"][0]["content"][1]["text"], "paint");
    assert_eq!(sent["modalities"][0], "image");
    assert_cost_headers(&edited, Some("0.0774"));

    let generation = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"paint","model":"openrouter-image"}"#,
    );
    let (generated, answered) =
        exchange(&fixture, &listener, generation, (200, OPENROUTER_REPLY)).await;
    assert_eq!(answered.status, 200);
    assert_eq!(
        json_of(&generated.expect("one provider call"))["messages"][0]["content"],
        "paint"
    );
    assert_cost_headers(&answered, None);
}

fn assert_cost_headers(answered: &Answer, provider: Option<&str>) {
    assert_eq!(
        header_of(&answered.headers, "x-litellm-response-cost").as_deref(),
        Some("0.0774")
    );
    assert_eq!(
        header_of(&answered.headers, "llm_provider-x-litellm-response-cost").as_deref(),
        provider
    );
    assert_public_image(answered);
}

fn assert_public_image(answered: &Answer) {
    let body = answered.body.as_ref().expect("a JSON body");
    assert_eq!(body["data"][0]["b64_json"], "QUJD");
    assert!(body.get("_hidden_params").is_none(), "{body}");
}

async fn rejection(
    fixture: &Fixture,
    listener: &TcpListener,
    parts: &[(&str, Option<&str>, &str)],
    detail: &str,
) {
    let request = edit_request("/v1/images/edits", parts);
    let (served, response) = tokio::join!(
        provider(listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 422, "{detail}");
    let body = answered.body.as_ref().expect("a JSON body");
    assert_eq!(body["detail"], detail);
    assert!(body.get("error").is_none());
    assert!(served.is_none());
}

#[tokio::test]
async fn edit_upload_rejections() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&plain_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    duplicate_spelling_rejections(&fixture, &listener).await;
    string_upload_rejections(&fixture, &listener).await;
}

async fn duplicate_spelling_rejections(fixture: &Fixture, listener: &TcpListener) {
    rejection(
        fixture,
        listener,
        &[
            ("image", Some("a.png"), "abc"),
            ("image[]", Some("b.png"), "def"),
        ],
        "Cannot specify both 'image' and 'image[]'",
    )
    .await;
    rejection(
        fixture,
        listener,
        &[
            ("mask", Some("m.png"), "ghi"),
            ("mask[]", Some("n.png"), "jkl"),
        ],
        "Cannot specify both 'mask' and 'mask[]'",
    )
    .await;
    rejection(
        fixture,
        listener,
        &[
            ("image", Some("a.png"), "abc"),
            ("image[]", Some("b.png"), "def"),
            ("mask", Some("m.png"), "ghi"),
            ("mask[]", Some("n.png"), "jkl"),
        ],
        "Cannot specify both 'image' and 'image[]'",
    )
    .await;
}

async fn string_upload_rejections(fixture: &Fixture, listener: &TcpListener) {
    rejection(
        fixture,
        listener,
        &[("model", None, "gpt-image-1"), ("image", None, "abc")],
        "'image' must be provided as a multipart file upload, not a string.",
    )
    .await;
    rejection(
        fixture,
        listener,
        &[("model", None, "gpt-image-1"), ("mask", None, "abc")],
        "'mask' must be provided as a multipart file upload, not a string.",
    )
    .await;
}
