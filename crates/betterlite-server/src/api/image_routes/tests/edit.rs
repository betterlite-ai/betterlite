use axum::http::header::AUTHORIZATION;
use betterlite_http_fixture::reply::reply as http_reply;
use betterlite_http_fixture::server::serve;
use rstest::rstest;

use super::*;
use crate::app::inference::chat_stream::tests::booted;
use crate::proxy_router::tests::router_over;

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
        "model_list:\n  - model_name: openrouter-image\n    litellm_params:\n      model: openrouter/google/gemini-2.5-flash-image\n      api_base: \"{base}?route=/chat/completions\"\n      api_key: sk-upstream\n      n: 2\n      drop_params: true\n      additional_drop_params: [quality]\ngeneral_settings:\n  master_key: sk-test\nrouter_settings:\n  num_retries: 0\n"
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

async fn priced_router(base: &str, registered: Option<&str>) -> Router {
    let params = if registered.is_none() {
        ", output_cost_per_image: 0.16"
    } else {
        ""
    };
    let yaml = format!(
        r#"model_list:
  - model_name: other-image
    litellm_params: {{model: openrouter/google/gemini-2.5-flash-image, api_base: "{base}", api_key: sk-other, output_cost_per_image: 0.53}}
    model_info: {{id: other}}
  - model_name: openrouter-image
    litellm_params: {{model: openrouter/google/gemini-2.5-flash-image, api_base: "{base}", api_key: sk-upstream{params}}}
    model_info: {{id: selected}}
general_settings: {{master_key: sk-test}}
router_settings: {{num_retries: 0}}
"#
    );
    let (app, server) = booted(&yaml).await;
    if let Some(rows) = registered {
        let entries = serde_json::from_str(rows).unwrap();
        let router = router_over(&server.config, entries);
        assert!(server.shared.router_views.handle.install(router));
    }
    app
}

const REGISTERED_PRICES: &str = r#"[
    {"model_name":"other-image","litellm_params":{"model":"openrouter/google/gemini-2.5-flash-image"},
     "model_info":{"id":"other","output_cost_per_image":0.53}},
    {"model_name":"openrouter-image","litellm_params":{"model":"openrouter/google/gemini-2.5-flash-image"},
     "model_info":{"id":"selected","output_cost_per_image":0.16}}
]"#;

const TWO_IMAGES: &str = r#"{"choices":[{"message":{"images":[
    {"image_url":{"url":"data:image/png;base64,QUJD"}},
    {"image_url":{"url":"https://images.example.test/second.png"}}
]}}]}"#;

#[rstest]
#[case::generation(false, Some(REGISTERED_PRICES), HEADER_PRICED, "0.16")]
#[case::edit(true, Some(REGISTERED_PRICES), HEADER_PRICED, "0.16")]
#[case::generation_params(false, None, HEADER_PRICED, "0.16")]
#[case::edit_params(true, None, HEADER_PRICED, "0.16")]
#[case::returned_count(false, Some(REGISTERED_PRICES), TWO_IMAGES, "0.32")]
#[case::provider_price(true, Some(REGISTERED_PRICES), OPENROUTER_REPLY, "0.0774")]
#[tokio::test]
async fn unpriced_image_uses_model_rate(
    #[case] edit: bool,
    #[case] registered: Option<&str>,
    #[case] body: &str,
    #[case] price: &str,
) {
    let headers = [("content-type", "application/json")];
    let reply = http_reply("200 OK", &headers, body);
    let serving = serve(reply, Duration::ZERO).unwrap();
    let base = format!("http://{}/api/v1", serving.address);
    let router = priced_router(&base, registered).await;
    let mut request = if edit {
        let parts = [
            ("model", None, "openrouter-image"),
            ("prompt", None, "paint"),
            ("image", Some("a.png"), "abc"),
        ];
        edit_request("/v1/images/edits", &parts)
    } else {
        generation_request(
            "/v1/images/generations",
            r#"{"model":"openrouter-image","prompt":"paint"}"#,
        )
    };
    request
        .headers_mut()
        .insert(AUTHORIZATION, HeaderValue::from_static("Bearer sk-test"));
    let answered = answer(router.oneshot(request).await.unwrap()).await;
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    serving.finish().unwrap();
    assert_eq!(answered.headers["x-litellm-model-id"], "selected");
    assert_eq!(answered.headers["x-litellm-response-cost"], price);
    assert_public_image(&answered);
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
