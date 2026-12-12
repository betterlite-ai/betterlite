use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo, ProxyTrust};
use betterlite_config::vertex::{GeminiThinkingSettings, VertexDispatchSettings};
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_http_fixture::reply::reply as http_reply;
use betterlite_http_fixture::request::Request as FixtureRequest;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::image_generation::reply::ImageGenerationReply;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_vertex::studio_image_generation::settings::DEFAULT_API_BASE as IMAGE_DEFAULT_BASE;
use http::header::{HeaderMap, HeaderValue};
use indexmap::IndexMap;
use secrecy::SecretString;
use serde_json::Number;

use crate::studio_dispatch::MODEL_PREFIX;

use super::super::media;
use super::{Capture, REJECTED_KEY_REPLY, audio, header, json_body, secret};

impl TranscriptionTransport for Capture {
    fn send(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        ready(Ok(self.reply(request)))
    }
}

fn thinking() -> GeminiThinkingSettings {
    GeminiThinkingSettings {
        budgets: [0; 8],
        default_thinking_level_low: false,
    }
}

fn dispatch(
    gemini_base: Option<&str>,
    generic_base: Option<&str>,
    environment_key: Option<&str>,
) -> VertexDispatchSettings {
    VertexDispatchSettings {
        project: None,
        location: None,
        credentials: None,
        generic_api_base: generic_base.map(str::to_owned),
        vertex_api_base: None,
        gemini_api_base: gemini_base.map(str::to_owned),
        generic_api_key: None,
        environment_key: environment_key.map(secret),
        palm_api_key: None,
        thinking: thinking(),
    }
}

fn deployment(model: &str, api_base: &str, api_key: Option<&str>) -> ChatDeployment {
    ChatDeployment::resolve(
        &ModelDeployment {
            model_name: String::from("studio"),
            litellm_params: LiteLlmParams {
                ssl_verify: None,
                model: Some(model.to_owned()),
                api_base: (!api_base.is_empty()).then(|| api_base.to_owned()),
                api_key: api_key.map(secret),
                api_version: None,
                timeout: None,
                stream_timeout: None,
                max_retries: None,
                rpm: None,
                tpm: None,
                weight: None,
            },
            model_info: ModelInfo::default(),
        },
        &OpenAiDefaults::default(),
    )
    .unwrap()
}

fn studio(listed: &ChatDeployment) -> Option<&str> {
    listed.litellm_model.strip_prefix(MODEL_PREFIX)
}

async fn image_url(settings: &VertexDispatchSettings, api_base: Option<&str>) -> String {
    let capture = Capture::new(r#"{"predictions":[]}"#);
    let listed = deployment("gemini/imagen-4.0-generate-001", "", Some("deployment-key"));
    let model = studio(&listed).unwrap();
    let optional = IndexMap::new();
    let input = media::StudioImageInput {
        model,
        prompt: "a lighthouse",
        optional_params: &optional,
        api_key: listed.api_key.as_ref(),
        api_base,
        created: 7,
        timeout: Duration::from_secs(9),
    };
    media::image_answer(&capture, settings, &input, input.timeout)
        .await
        .unwrap();
    capture.take().url.as_str().to_owned()
}

async fn image_failure(
    capture: &Capture,
    settings: &VertexDispatchSettings,
    listed: &ChatDeployment,
) -> media::StudioFailure {
    let model = studio(listed).unwrap();
    let optional = IndexMap::new();
    let input = media::StudioImageInput {
        model,
        prompt: "a lighthouse",
        optional_params: &optional,
        api_key: listed.api_key.as_ref(),
        api_base: None,
        created: 7,
        timeout: Duration::from_secs(9),
    };
    media::image_answer(capture, settings, &input, input.timeout)
        .await
        .unwrap_err()
}

fn assert_pooled_imagen_request(request: &FixtureRequest) {
    assert_eq!(
        request.line,
        "POST /models/imagen-4.0-generate-001:predict HTTP/1.1"
    );
    assert!(
        request
            .head
            .to_lowercase()
            .contains("x-goog-api-key: deployment-key")
    );
}

// get_complete_url takes the call's base, then litellm.api_base, then GEMINI_API_BASE, then the v1beta default.
#[tokio::test]
async fn the_image_base_falls_back_in_litellms_order() {
    assert_eq!(
        image_url(
            &dispatch(Some("https://gemini.example"), None, None),
            Some("https://deployment.example")
        )
        .await,
        "https://deployment.example/models/imagen-4.0-generate-001:predict"
    );
    assert_eq!(
        image_url(
            &dispatch(
                Some("https://gemini.example"),
                Some("https://generic.example"),
                None
            ),
            None
        )
        .await,
        "https://generic.example/models/imagen-4.0-generate-001:predict"
    );
    assert_eq!(
        image_url(&dispatch(Some("https://gemini.example"), None, None), None).await,
        "https://gemini.example/models/imagen-4.0-generate-001:predict"
    );
    assert_eq!(
        image_url(&dispatch(None, None, None), None).await,
        format!("{IMAGE_DEFAULT_BASE}/models/imagen-4.0-generate-001:predict")
    );
}

#[tokio::test]
async fn the_studio_image_call_posts_the_imagen_request() {
    let capture = Capture::new(r#"{"predictions":[{"bytesBase64Encoded":"aGk="}]}"#);
    let settings = dispatch(None, None, Some("environment-key"));
    let listed = deployment(
        "gemini/imagen-4.0-generate-001",
        "https://deployment.example",
        Some("deployment-key"),
    );
    let mut optional = IndexMap::new();
    optional.insert(String::from("n"), Json::Number(Number::from(2_u32)));
    let model = studio(&listed).unwrap();
    let input = media::StudioImageInput {
        model,
        prompt: "a lighthouse",
        optional_params: &optional,
        api_key: listed.api_key.as_ref(),
        api_base: Some("https://deployment.example"),
        created: 7,
        timeout: Duration::from_secs(9),
    };
    media::image_answer(&capture, &settings, &input, input.timeout)
        .await
        .unwrap();

    let sent = capture.take();
    assert_eq!(sent.method.as_str(), "POST");
    assert_eq!(
        sent.url.as_str(),
        "https://deployment.example/models/imagen-4.0-generate-001:predict"
    );
    assert_eq!(header(&sent.headers, "x-goog-api-key"), "deployment-key");
    assert_eq!(header(&sent.headers, "content-type"), "application/json");
    assert_eq!(sent.deadline, Duration::from_secs(9));
    let body = json_body(&sent);
    let instance = &body.get("instances").unwrap().as_array().unwrap()[0];
    assert_eq!(
        instance.get("prompt").unwrap().as_str(),
        Some("a lighthouse")
    );
    let sample_count = body.get("parameters").unwrap().get("sampleCount");
    assert_eq!(sample_count.unwrap().as_u64(), Some(2));
}

// the pooled client is the transport the mounted image route hands the Studio generation call
#[tokio::test]
async fn the_pooled_client_sends_the_studio_image_request() {
    let serving = serve(
        http_reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"predictions":[{"bytesBase64Encoded":"aGk="}]}"#,
        ),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
        .expect("the proxy policy resolves");
    let client = ProxiedClient::outbound(&Arc::new(policy)).expect("the proxied client builds");
    let base = format!("http://{}", serving.address);
    let settings = dispatch(Some(base.as_str()), None, None);
    let listed = deployment("gemini/imagen-4.0-generate-001", "", Some("deployment-key"));
    let optional = IndexMap::new();
    let model = studio(&listed).unwrap();
    let input = media::StudioImageInput {
        model,
        prompt: "a lighthouse",
        optional_params: &optional,
        api_key: listed.api_key.as_ref(),
        api_base: None,
        created: 7,
        timeout: Duration::from_secs(9),
    };
    let (generated, _) = media::image_answer(&client, &settings, &input, input.timeout)
        .await
        .unwrap();
    assert_eq!(generated.data[0].b64_json.as_deref(), Some("aGk="));
    let request = serving.finish().expect("the fixture request");
    assert_pooled_imagen_request(&request);
}

// ImageResponse always carries created and usage, and an ImageDatum carries all four of its fields.
const IMAGEN_REPLY_BODY: &str = r#"{"background":null,"created":7,"data":[{"b64_json":"aGk=","provider_specific_fields":null,"revised_prompt":null,"url":null}],"output_format":null,"quality":null,"size":null,"usage":{"input_tokens":0,"input_tokens_details":{"image_tokens":0,"text_tokens":0},"output_tokens":0,"total_tokens":0}}"#;

#[tokio::test]
async fn an_imagen_reply_is_projected_into_the_openai_image_response() {
    let capture = Capture::new(r#"{"predictions":[{"bytesBase64Encoded":"aGk="}]}"#);
    let settings = dispatch(None, None, Some("environment-key"));
    let listed = deployment(
        "gemini/imagen-4.0-generate-001",
        "https://deployment.example",
        Some("deployment-key"),
    );
    let optional = IndexMap::new();
    let model = studio(&listed).unwrap();
    let input = media::StudioImageInput {
        model,
        prompt: "a lighthouse",
        optional_params: &optional,
        api_key: listed.api_key.as_ref(),
        api_base: None,
        created: 7,
        timeout: Duration::from_secs(9),
    };
    let (reply, body) = media::image_answer(&capture, &settings, &input, input.timeout)
        .await
        .unwrap();
    assert_eq!(reply.created, 7);
    assert_eq!(reply.data[0].b64_json.as_deref(), Some("aGk="));
    assert_eq!(reply.usage.input_tokens, 0);
    assert_eq!(reply.usage.total_tokens, 0);
    assert!(reply.usage.extra.is_empty());
    assert_eq!(
        body,
        serde_json::from_str::<Json>(IMAGEN_REPLY_BODY).unwrap()
    );
}

const GEMINI_IMAGE_REPLY: &str = r#"{"candidates":[{"content":{"parts":[{"inlineData":{"data":"aGk="},"thoughtSignature":"c2ln"}]}}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"totalTokenCount":5,"promptTokensDetails":[{"modality":"TEXT","tokenCount":1},{"modality":"IMAGE","tokenCount":2}],"candidatesTokensDetails":[{"modality":"IMAGE","tokenCount":2}]}}"#;

async fn gemini_image_answer() -> (ImageGenerationReply, OutboundRequest) {
    let capture = Capture::new(GEMINI_IMAGE_REPLY);
    let settings = dispatch(Some("https://gemini.example"), None, None);
    let listed = deployment(
        "gemini/gemini-2.5-flash-image",
        "https://deployment.example",
        Some("deployment-key"),
    );
    let optional = IndexMap::new();
    let model = studio(&listed).unwrap();
    let input = media::StudioImageInput {
        model,
        prompt: "a lighthouse",
        optional_params: &optional,
        api_key: listed.api_key.as_ref(),
        api_base: None,
        created: 7,
        timeout: Duration::from_secs(9),
    };
    let (reply, _) = media::image_answer(&capture, &settings, &input, input.timeout)
        .await
        .unwrap();
    (reply, capture.take())
}

#[tokio::test]
async fn a_gemini_image_answer_keeps_its_signature_and_usage() {
    let (reply, sent) = gemini_image_answer().await;
    assert_eq!(
        sent.url.as_str(),
        "https://gemini.example/models/gemini-2.5-flash-image:generateContent"
    );
    let body = json_body(&sent);
    let part = body.get("contents").unwrap().as_array().unwrap()[0]
        .get("parts")
        .unwrap()
        .as_array()
        .unwrap()[0]
        .as_object()
        .unwrap();
    assert_eq!(part.get("text").unwrap().as_str(), Some("a lighthouse"));
    assert!(body.get("generationConfig").is_some());
    let image = &reply.data[0];
    assert_eq!(
        image
            .provider_specific_fields
            .as_ref()
            .unwrap()
            .get("thought_signature"),
        Some(&Json::Text(String::from("c2ln")))
    );
}

#[tokio::test]
async fn the_gemini_image_answer_reports_its_usage() {
    let (reply, _) = gemini_image_answer().await;
    let usage = &reply.usage;
    assert_eq!(usage.input_tokens, 3);
    assert_eq!(usage.input_tokens_details.image_tokens, 2);
    assert_eq!(usage.input_tokens_details.text_tokens, 1);
    assert_eq!(usage.output_tokens, 2);
    assert_eq!(usage.total_tokens, 5);
    assert_eq!(usage.prompt_tokens, Some(3));
    assert_eq!(usage.completion_tokens, Some(2));
    assert!(usage.extra.contains_key("output_tokens_details"));
    assert!(!usage.extra.contains_key("web_search_requests"));
    assert_eq!(
        usage.extra.get("prompt_tokens_details"),
        Some(&Json::Object(IndexMap::from([
            (
                String::from("image_tokens"),
                Json::Number(Number::from(2_u32)),
            ),
            (
                String::from("text_tokens"),
                Json::Number(Number::from(1_u32)),
            ),
        ])))
    );
}

#[tokio::test]
async fn the_studio_image_call_requires_the_gemini_key_alone() {
    let capture = Capture::new("{}");
    let settings = dispatch(None, None, Some("environment-key"));
    let listed = deployment("gemini/imagen-4.0-generate-001", "", None);
    let failure = image_failure(&capture, &settings, &listed).await;
    assert_eq!(failure.status, 500);
    assert_eq!(failure.message, "GEMINI_API_KEY is not set");
}

#[tokio::test]
async fn a_rejected_studio_image_key_is_an_authentication_failure() {
    let capture = Capture::with_status(400, REJECTED_KEY_REPLY);
    let settings = dispatch(None, None, None);
    let listed = deployment(
        "gemini/imagen-4.0-generate-001",
        "https://deployment.example",
        Some("deployment-key"),
    );
    let failure = image_failure(&capture, &settings, &listed).await;
    assert_eq!(failure.status, 401);
    assert_eq!(failure.message, REJECTED_KEY_REPLY);
}

#[tokio::test]
async fn a_studio_image_status_takes_the_vertex_mapping() {
    let settings = dispatch(None, None, None);
    let listed = deployment(
        "gemini/imagen-4.0-generate-001",
        "https://deployment.example",
        Some("deployment-key"),
    );
    let throttled = Capture::with_status(429, "{}");
    assert_eq!(
        image_failure(&throttled, &settings, &listed).await.status,
        429
    );
    let missing = Capture::with_status(404, "{}");
    assert_eq!(
        image_failure(&missing, &settings, &listed).await.status,
        404
    );
    let unmapped = Capture::with_status(418, "{}");
    assert_eq!(
        image_failure(&unmapped, &settings, &listed).await.status,
        500
    );
    let binary = Capture::with_bytes(500, vec![0xff]);
    let failure = image_failure(&binary, &settings, &listed).await;
    assert_eq!(failure.status, 500);
    assert_eq!(failure.message, "the 500 answer is not UTF-8 text");
}

#[tokio::test]
async fn a_non_json_studio_image_answer_falls_back_to_500() {
    let capture = Capture::new("not json");
    let settings = dispatch(None, None, None);
    let listed = deployment(
        "gemini/imagen-4.0-generate-001",
        "https://deployment.example",
        Some("deployment-key"),
    );
    let failure = image_failure(&capture, &settings, &listed).await;
    assert_eq!(failure.status, 500);
    assert_eq!(failure.message, "the Studio image reply is not JSON");
}

#[tokio::test]
async fn a_studio_image_usage_that_is_not_an_object_falls_back_to_500() {
    let capture = Capture::new(r#"{"candidates":[],"usageMetadata":3}"#);
    let settings = dispatch(None, None, None);
    let listed = deployment(
        "gemini/gemini-2.5-flash-image",
        "https://deployment.example",
        Some("deployment-key"),
    );
    let failure = image_failure(&capture, &settings, &listed).await;
    assert_eq!(failure.status, 500);
    assert_eq!(
        failure.message,
        "the Studio image usageMetadata is not an object"
    );
}

fn edit_input<'request>(
    listed: &'request ChatDeployment,
    optional: &'request IndexMap<String, Json>,
    api_base: Option<&'request str>,
) -> media::StudioImageEditInput<'request> {
    media::StudioImageEditInput {
        model: studio(listed).unwrap(),
        prompt: Some("add a hat"),
        images: vec![b"GIF89a".to_vec()],
        optional_params: optional,
        api_key: listed.api_key.as_ref(),
        api_base,
        created: 7,
        timeout: Duration::from_secs(9),
    }
}

#[tokio::test]
async fn the_studio_image_edit_call_posts_a_generate_content_request() {
    let capture =
        Capture::new(r#"{"candidates":[{"content":{"parts":[{"inlineData":{"data":"aGk="}}]}}]}"#);
    let settings = dispatch(None, None, Some("environment-key"));
    let listed = deployment(
        "gemini/gemini-2.5-flash-image",
        "https://deployment.example",
        Some("deployment-key"),
    );
    let optional = IndexMap::new();
    let input = edit_input(&listed, &optional, Some("https://deployment.example"));
    media::image_answer(&capture, &settings, &input, input.timeout)
        .await
        .unwrap();

    let sent = capture.take();
    assert_eq!(sent.method.as_str(), "POST");
    assert_eq!(
        sent.url.as_str(),
        "https://deployment.example/models/gemini-2.5-flash-image:generateContent"
    );
    assert_eq!(header(&sent.headers, "x-goog-api-key"), "deployment-key");
    assert_eq!(header(&sent.headers, "content-type"), "application/json");
    assert_eq!(sent.deadline, Duration::from_secs(9));
    let body = json_body(&sent);
    let parts = body.get("contents").unwrap().as_array().unwrap()[0]
        .get("parts")
        .unwrap()
        .as_array()
        .unwrap();
    let inline = parts[0].as_object().unwrap().get("inlineData").unwrap();
    assert_eq!(inline.get("mimeType").unwrap().as_str(), Some("image/gif"));
    assert_eq!(inline.get("data").unwrap().as_str(), Some("R0lGODlh"));
    assert_eq!(parts[1].get("text").unwrap().as_str(), Some("add a hat"));
    assert!(body.get("generationConfig").is_some());
}

const GEMINI_EDIT_REPLY: &str = r#"{"candidates":[{"content":{"parts":[{"inlineData":{"data":"aGk="},"thoughtSignature":"c2ln"}]}}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"totalTokenCount":5}}"#;
const GEMINI_EDIT_REPLY_BODY: &str = r#"{"background":null,"created":7,"data":[{"b64_json":"aGk=","provider_specific_fields":null,"revised_prompt":null,"url":null}],"output_format":null,"quality":null,"size":null,"usage":{"input_tokens":3,"input_tokens_details":{"image_tokens":0,"text_tokens":0},"output_tokens":2,"output_tokens_details":{"image_tokens":2,"text_tokens":0},"total_tokens":5}}"#;

#[tokio::test]
async fn a_gemini_edit_answer_is_projected_without_its_signature() {
    let capture = Capture::new(GEMINI_EDIT_REPLY);
    let settings = dispatch(Some("https://gemini.example"), None, None);
    let listed = deployment(
        "gemini/gemini-2.5-flash-image",
        "https://deployment.example",
        Some("deployment-key"),
    );
    let optional = IndexMap::new();
    let input = edit_input(&listed, &optional, None);
    let (edited, body) = media::image_answer(&capture, &settings, &input, input.timeout)
        .await
        .unwrap();

    assert_eq!(edited.created, 7);
    assert_eq!(edited.data[0].b64_json.as_deref(), Some("aGk="));
    assert!(edited.data[0].provider_specific_fields.is_none());
    assert_eq!(
        capture.take().url.as_str(),
        "https://gemini.example/models/gemini-2.5-flash-image:generateContent"
    );
    let usage = &edited.usage;
    assert_eq!(usage.input_tokens, 3);
    assert_eq!(usage.output_tokens, 2);
    assert_eq!(usage.total_tokens, 5);
    assert_eq!(usage.prompt_tokens, Some(3));
    assert_eq!(usage.completion_tokens, Some(2));
    assert_eq!(
        body,
        serde_json::from_str::<Json>(GEMINI_EDIT_REPLY_BODY).unwrap()
    );
}

#[tokio::test]
async fn a_rejected_studio_edit_key_is_an_authentication_failure() {
    let capture = Capture::with_status(400, REJECTED_KEY_REPLY);
    let settings = dispatch(None, None, None);
    let listed = deployment(
        "gemini/gemini-2.5-flash-image",
        "https://deployment.example",
        Some("deployment-key"),
    );
    let optional = IndexMap::new();
    let input = edit_input(&listed, &optional, None);
    let failure = media::image_answer(&capture, &settings, &input, input.timeout)
        .await
        .unwrap_err();
    assert_eq!(failure.status, 401);
    assert_eq!(failure.message, REJECTED_KEY_REPLY);
}

#[tokio::test]
async fn a_non_json_studio_edit_answer_falls_back_to_500() {
    let settings = dispatch(None, None, None);
    let listed = deployment(
        "gemini/gemini-2.5-flash-image",
        "https://deployment.example",
        Some("deployment-key"),
    );
    let optional = IndexMap::new();
    let input = edit_input(&listed, &optional, None);
    // The edit decoder checks for an object before parsing its contents.
    for (body, message) in [
        ("{", "the Google image reply is not JSON"),
        (
            "not json",
            "the Google image reply does not match the image response at the document root",
        ),
    ] {
        let capture = Capture::new(body);
        let failure = media::image_answer(&capture, &settings, &input, input.timeout)
            .await
            .unwrap_err();
        assert_eq!(failure.status, 500);
        assert_eq!(failure.message, message);
    }
}

#[tokio::test]
async fn a_studio_edit_usage_that_is_not_an_object_falls_back_to_500() {
    let capture = Capture::new(r#"{"candidates":[],"usageMetadata":3}"#);
    let settings = dispatch(None, None, None);
    let listed = deployment(
        "gemini/gemini-2.5-flash-image",
        "https://deployment.example",
        Some("deployment-key"),
    );
    let optional = IndexMap::new();
    let input = edit_input(&listed, &optional, None);
    let failure = media::image_answer(&capture, &settings, &input, input.timeout)
        .await
        .unwrap_err();
    assert_eq!(failure.status, 500);
    assert_eq!(
        failure.message,
        "the Studio image usageMetadata is not an object"
    );
}

fn transcription_form() -> IndexMap<String, Json> {
    IndexMap::from([
        (
            String::from("model"),
            Json::Text(String::from("studio-alias")),
        ),
        (String::from("language"), Json::Text(String::from("en"))),
        (
            String::from("response_format"),
            Json::Text(String::from("json")),
        ),
    ])
}

fn transcription_input<'request>(
    model: &'request str,
    clip: &'request ProcessedAudioFile,
    data: &'request IndexMap<String, Json>,
    api_key: Option<&'request SecretString>,
    api_base: Option<&'request str>,
) -> media::StudioTranscriptionInput<'request> {
    media::StudioTranscriptionInput {
        model,
        audio: clip,
        data,
        api_key,
        api_base,
        timeout: Duration::from_secs(11),
    }
}

const COMPLETED_REPLY: &str = r#"{"status":"completed","steps":[{"type":"model_output","content":[{"type":"text","text":"hello","annotations":[{"type":"word_info","text":"hello","start_offset":"0s","end_offset":"0.5s","speaker":"1"}]}]}],"usage":{"total_tokens":12,"total_input_tokens":10,"total_output_tokens":2,"input_tokens_by_modality":[{"modality":"audio","tokens":7}]}}"#;
const EMPTY_COMPLETED_REPLY: &str = r#"{"status":"completed","steps":[]}"#;

async fn studio_transcription_answer() -> (media::StudioTranscriptionReply, OutboundRequest) {
    let clip = audio();
    let data = transcription_form();
    let settings = dispatch(
        Some("https://studio.example"),
        None,
        Some("environment-key"),
    );
    let listed = deployment("gemini/gemini-2.5-flash", "", Some("deployment-key"));
    let capture = Capture::new(EMPTY_COMPLETED_REPLY);
    let input = transcription_input(
        studio(&listed).unwrap(),
        &clip,
        &data,
        listed.api_key.as_ref(),
        None,
    );
    let reply = media::transcribe(&capture, &settings, &input)
        .await
        .unwrap();
    (reply, capture.take())
}

#[tokio::test]
async fn the_studio_transcription_call_posts_an_interaction() {
    let (reply, sent) = studio_transcription_answer().await;
    assert_eq!(reply.response.text.as_deref(), Some(""));
    assert_eq!(sent.method.as_str(), "POST");
    assert_eq!(
        sent.url.as_str(),
        "https://studio.example/v1beta/interactions"
    );
    assert_eq!(header(&sent.headers, "x-goog-api-key"), "deployment-key");
    assert_eq!(header(&sent.headers, "content-type"), "application/json");
    assert_eq!(header(&sent.headers, "api-revision"), "2026-05-20");
    assert_eq!(sent.deadline, Duration::from_secs(11));
}

#[tokio::test]
async fn the_studio_transcription_body_carries_the_audio_and_language() {
    let (_, sent) = studio_transcription_answer().await;
    let body = json_body(&sent);
    assert_eq!(
        body.get("model").unwrap().as_str(),
        Some("gemini-2.5-flash")
    );
    let audio_input = body.get("input").unwrap().as_array().unwrap()[0]
        .as_object()
        .unwrap();
    assert_eq!(audio_input.get("type").unwrap().as_str(), Some("audio"));
    assert_eq!(audio_input.get("data").unwrap().as_str(), Some("YXVkaW8="));
    assert_eq!(
        audio_input.get("mime_type").unwrap().as_str(),
        Some("audio/flac")
    );
    let codes = body
        .get("generation_config")
        .unwrap()
        .get("transcription_config")
        .unwrap()
        .get("language_codes")
        .unwrap();
    assert_eq!(codes.as_array().unwrap()[0].as_str(), Some("en-US"));
}

#[tokio::test]
async fn the_studio_transcription_reply_projects_its_words_and_usage() {
    let clip = audio();
    let data = transcription_form();
    let settings = dispatch(
        Some("https://studio.example"),
        None,
        Some("environment-key"),
    );
    let listed = deployment("gemini/gemini-2.5-flash", "", None);
    let model = studio(&listed).unwrap();
    let capture = Capture::new(COMPLETED_REPLY);
    let input = transcription_input(model, &clip, &data, None, None);
    let reply = media::transcribe(&capture, &settings, &input)
        .await
        .unwrap();
    assert_eq!(reply.response.text.as_deref(), Some("hello"));
    let extra = &reply.response.extra;
    assert_eq!(extra.get("task").unwrap().as_str(), Some("transcribe"));
    let words = extra.get("words").unwrap().as_array().unwrap();
    assert_eq!(words[0].get("word").unwrap().as_str(), Some("hello"));
    assert_eq!(words[0].get("speaker").unwrap().as_str(), Some("1"));
    assert_eq!(extra.get("duration").unwrap().as_f64(), Some(0.5_f64));
    let usage = extra.get("usage").unwrap().as_object().unwrap();
    assert_eq!(usage.get("total_tokens").unwrap().as_i64(), Some(12));
    assert_eq!(usage.get("input_tokens").unwrap().as_i64(), Some(10));
    let details = usage
        .get("input_token_details")
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(details.get("audio_tokens").unwrap().as_i64(), Some(7));
    assert_eq!(details.get("text_tokens").unwrap().as_i64(), Some(3));
}

#[tokio::test]
async fn the_studio_transcription_reply_keeps_the_provider_headers() {
    let mut headers = HeaderMap::new();
    headers.insert("x-request-id", HeaderValue::from_static("req-1"));
    headers.insert(
        "x-ratelimit-remaining-requests",
        HeaderValue::from_static("9"),
    );
    let capture = Capture::with_reply(200, headers, EMPTY_COMPLETED_REPLY.as_bytes().to_vec());
    let clip = audio();
    let data = transcription_form();
    let settings = dispatch(
        Some("https://studio.example"),
        None,
        Some("environment-key"),
    );
    let listed = deployment("gemini/gemini-2.5-flash", "", None);
    let model = studio(&listed).unwrap();
    let input = transcription_input(
        model,
        &clip,
        &data,
        None,
        Some("https://deployment.example"),
    );
    let reply = media::transcribe(&capture, &settings, &input)
        .await
        .unwrap();
    assert_eq!(
        capture.take().url.as_str(),
        "https://deployment.example/v1beta/interactions"
    );
    assert_eq!(
        reply.additional_headers.get("llm_provider-x-request-id"),
        Some(&Json::Text(String::from("req-1")))
    );
    assert!(
        reply
            .additional_headers
            .contains_key("x-ratelimit-remaining-requests")
    );
}

#[tokio::test]
async fn the_studio_transcription_key_prefers_the_deployment_then_the_environment() {
    let clip = audio();
    let data = transcription_form();
    let settings = dispatch(
        Some("https://studio.example"),
        None,
        Some("environment-key"),
    );
    let keyed = deployment("gemini/gemini-2.5-flash", "", Some("deployment-key"));
    let model = studio(&keyed).unwrap();
    let capture = Capture::new(EMPTY_COMPLETED_REPLY);
    let input = transcription_input(model, &clip, &data, keyed.api_key.as_ref(), None);
    media::transcribe(&capture, &settings, &input)
        .await
        .unwrap();
    assert_eq!(
        header(&capture.take().headers, "x-goog-api-key"),
        "deployment-key"
    );

    let keyless = deployment("gemini/gemini-2.5-flash", "", None);
    let keyless_model = studio(&keyless).unwrap();
    let keyless_capture = Capture::new(EMPTY_COMPLETED_REPLY);
    let keyless_input = transcription_input(keyless_model, &clip, &data, None, None);
    media::transcribe(&keyless_capture, &settings, &keyless_input)
        .await
        .unwrap();
    assert_eq!(
        header(&keyless_capture.take().headers, "x-goog-api-key"),
        "environment-key"
    );
}

#[tokio::test]
async fn the_studio_transcription_without_a_key_answers_401() {
    let clip = audio();
    let data = transcription_form();
    let settings = dispatch(None, None, None);
    let listed = deployment("gemini/gemini-2.5-flash", "", None);
    let model = studio(&listed).unwrap();
    let capture = Capture::new(EMPTY_COMPLETED_REPLY);
    let input = transcription_input(model, &clip, &data, None, None);
    let failure = media::transcribe(&capture, &settings, &input)
        .await
        .err()
        .expect("the transcription failure");
    assert_eq!(failure.status, 401);
    assert_eq!(
        failure.message,
        "Google API key is required. Set GOOGLE_API_KEY or GEMINI_API_KEY."
    );
}

#[tokio::test]
async fn a_studio_transcription_rejection_is_classified_from_the_answer_text() {
    let clip = audio();
    let data = transcription_form();
    let settings = dispatch(
        Some("https://studio.example"),
        None,
        Some("environment-key"),
    );
    let listed = deployment("gemini/gemini-2.5-flash", "", None);
    let model = studio(&listed).unwrap();
    let input = transcription_input(model, &clip, &data, None, None);

    let rejected = Capture::with_status(400, REJECTED_KEY_REPLY);
    let rejected_failure = media::transcribe(&rejected, &settings, &input)
        .await
        .err()
        .expect("the transcription failure");
    assert_eq!(rejected_failure.status, 401);
    assert_eq!(rejected_failure.message, REJECTED_KEY_REPLY);

    let incomplete = Capture::new(r#"{"status":"failed"}"#);
    let incomplete_failure = media::transcribe(&incomplete, &settings, &input)
        .await
        .err()
        .expect("the transcription failure");
    assert_eq!(incomplete_failure.status, 500);
    assert!(incomplete_failure.message.contains("did not complete"));

    let not_json = Capture::new("not json");
    let not_json_failure = media::transcribe(&not_json, &settings, &input)
        .await
        .err()
        .expect("the transcription failure");
    assert_eq!(not_json_failure.status, 500);
    assert_eq!(
        not_json_failure.message,
        "the Gemini Interactions reply is not JSON"
    );
}
