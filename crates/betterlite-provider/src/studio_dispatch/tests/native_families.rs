use std::time::Duration;

use betterlite_config::sections::studio_identity::DEFAULT_API_BASE;
use betterlite_models::decisions::Json as WireJson;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::google_token_counter::counter::{CountTokensCall, StudioTokenCounter};
use betterlite_vertex::google_token_counter::deployment::DeploymentParams;
use betterlite_vertex::studio_identity::models::get_models;
use betterlite_vertex::studio_interactions::credentials::StudioParams;
use betterlite_vertex::studio_interactions::request::{InteractionOptions, Target};
use betterlite_vertex::studio_interactions::urls::Lifecycle;
use indexmap::IndexMap;

use super::super::native::interactions::{GeminiInteractions, InteractionCreate, LifecycleRequest};
use super::{
    Capture, RequestBody, StudioSettings, assert_studio_headers, secret, transcription_settings,
};

const STUDIO_INTERACTIONS_URL: &str =
    "https://generativelanguage.googleapis.com/v1beta/interactions";
const STUDIO_INTERACTIONS_STREAM_URL: &str =
    "https://generativelanguage.googleapis.com/v1beta/interactions?alt=sse";
const STUDIO_CANCEL_URL: &str =
    "https://generativelanguage.googleapis.com/v1beta/interactions/int_1:cancel";

fn interaction_request<'call>(
    options: &'call InteractionOptions,
    input: Option<&'call WireJson>,
) -> InteractionCreate<'call> {
    InteractionCreate {
        model: Some("gemini/gemini-2.5-flash"),
        agent: None,
        input,
        options,
    }
}

fn wire_json(text: &str) -> WireJson {
    serde_json::from_str(text).unwrap()
}

#[test]
fn interactions_build_the_studio_url_headers_and_lifecycle_paths() {
    let settings = transcription_settings();
    let adapter = GeminiInteractions { settings };
    let params = StudioParams {
        api_key: Some(secret("studio-key")),
    };
    let caller = IndexMap::new();
    let options = InteractionOptions {
        tools: None,
        system_instruction: None,
        stream: Some(true),
        store: None,
        background: None,
        environment: None,
        response_modalities: None,
        previous_interaction_id: None,
        response_format: None,
        response_mime_type: None,
        generation_config: None,
    };
    let request = interaction_request(&options, None);
    let create = adapter.create(&request, &caller, None, &params).unwrap();
    assert_eq!(create.url, STUDIO_INTERACTIONS_STREAM_URL);
    assert_studio_headers(&create.headers);
    let cancel = adapter
        .lifecycle(&LifecycleRequest {
            action: Lifecycle::Cancel,
            interaction_id: "int_1",
            caller: &caller,
            api_base: None,
            params: &params,
        })
        .unwrap();
    assert_eq!(cancel.url, STUDIO_CANCEL_URL);
}

#[test]
fn interactions_without_a_key_answer_the_studio_missing_key_error() {
    let adapter = GeminiInteractions::default();
    let caller = IndexMap::new();
    let options = InteractionOptions::default();
    let request = interaction_request(&options, None);
    let error = adapter
        .create(&request, &caller, None, &StudioParams::default())
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Google API key is required. Set GOOGLE_API_KEY or GEMINI_API_KEY environment variable."
    );
}

// The create call runs B1370's transform: gemini/ leaves the model and image_config becomes an image response format.
#[test]
fn interactions_create_composes_the_transformed_request() {
    let adapter = GeminiInteractions::default();
    let mut generation_config = IndexMap::new();
    generation_config.insert(
        String::from("image_config"),
        wire_json(r#"{"aspect_ratio":"1:1"}"#),
    );
    let options = InteractionOptions {
        tools: None,
        system_instruction: None,
        stream: None,
        store: None,
        background: None,
        environment: None,
        response_modalities: None,
        previous_interaction_id: None,
        response_format: None,
        response_mime_type: None,
        generation_config: Some(generation_config),
    };
    let input = wire_json(r#""draw a cat""#);
    let request = interaction_request(&options, Some(&input));
    let params = StudioParams {
        api_key: Some(secret("studio-key")),
    };
    let call = adapter
        .create(&request, &IndexMap::new(), None, &params)
        .unwrap();
    let expected = Target::Model {
        model: String::from("gemini-2.5-flash"),
    };
    assert_eq!(call.body.target, expected);
    assert_eq!(call.body.input, Some(input));
    assert_eq!(call.body.options.generation_config, None);
    assert_eq!(
        call.body.options.response_format,
        Some(wire_json(r#"{"type":"image","aspect_ratio":"1:1"}"#))
    );
}

// the request stream flag decides alt=sse; the default body carries no stream
#[test]
fn interactions_create_leaves_streaming_out_of_the_default_url() {
    let adapter = GeminiInteractions::default();
    let options = InteractionOptions {
        tools: None,
        system_instruction: None,
        stream: None,
        store: None,
        background: None,
        environment: None,
        response_modalities: None,
        previous_interaction_id: None,
        response_format: None,
        response_mime_type: None,
        generation_config: None,
    };
    let request = interaction_request(&options, None);
    let params = StudioParams {
        api_key: Some(secret("studio-key")),
    };
    let call = adapter
        .create(&request, &IndexMap::new(), None, &params)
        .unwrap();
    assert_eq!(call.url, STUDIO_INTERACTIONS_URL);
}

#[test]
fn interactions_project_the_upstream_headers_the_way_b206_reads_them() {
    let adapter = GeminiInteractions::default();
    let mut headers = IndexMap::new();
    headers.insert(String::from("x-request-id"), String::from("req-1"));
    headers.insert(
        String::from("x-ratelimit-remaining-requests"),
        String::from("9"),
    );
    let response = adapter
        .decode(
            200,
            &headers,
            br#"{"id":"int_1","object":"interaction","status":"completed"}"#,
        )
        .unwrap();
    assert_eq!(response.record.id.as_deref(), Some("int_1"));
    let projected = response.hidden_params.additional_headers.unwrap();
    assert_eq!(
        projected.get("llm_provider-x-request-id"),
        Some(&WireJson::Text(String::from("req-1")))
    );
    assert_eq!(
        projected.get("x-ratelimit-remaining-requests"),
        Some(&WireJson::Text(String::from("9")))
    );
    assert_eq!(
        projected.get("llm_provider-x-ratelimit-remaining-requests"),
        Some(&WireJson::Text(String::from("9")))
    );
}

fn count_call(contents: &WireJson) -> CountTokensCall<'_> {
    let vertex = VertexParams {
        project: None,
        ai_project: None,
        location: None,
        ai_location: None,
        credentials: None,
        ai_credentials: None,
    };
    CountTokensCall {
        model_to_use: "gemini-2.5-flash",
        messages: &[],
        contents: Some(contents),
        deployment: DeploymentParams {
            model: Some("gemini/gemini-2.5-flash"),
            api_key: None,
            gemini_api_key: None,
            api_base: Some("https://studio.example.com"),
            timeout: None,
            vertex,
            vertex_count_tokens_location: None,
        },
        request_model: "gemini-2.5-flash",
        tools: None,
        system: None,
    }
}

// B1330's countTokens call runs through the native counter with the boot key and the caller's contents.
#[tokio::test]
async fn the_native_counter_runs_the_studio_count_tokens_call() {
    let capture = Capture::new(r#"{"totalTokens":7}"#);
    let settings = StudioSettings {
        environment_key: Some(secret("studio-key")),
        generic_api_key: None,
        api_base: String::from(DEFAULT_API_BASE),
    };
    let contents = wire_json(r#"[{"role":"user","parts":[{"text":"hello"}]}]"#);
    let call = count_call(&contents);
    let counter = StudioTokenCounter { settings };
    let reply = counter
        .count_tokens(&capture, &call, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(reply.total_tokens, 7);
    let captured = capture.take();
    assert_eq!(captured.method.as_str(), "POST");
    assert_eq!(
        captured.url.as_str(),
        "https://studio.example.com/v1beta/models/gemini-2.5-flash:countTokens"
    );
    assert_eq!(
        super::header(&captured.headers, "x-goog-api-key"),
        "studio-key"
    );
    assert_eq!(captured.deadline, Duration::from_secs(10));
    let body = super::json_body(&captured);
    let expected = serde_json::to_value(&contents).unwrap();
    assert_eq!(body.get("contents"), Some(&expected));
}

// B1331's GET /v1beta/models runs through the native model list and keeps the gemini/ prefixing.
#[tokio::test]
async fn the_native_models_list_runs_the_studio_models_call() {
    let capture = Capture::new(r#"{"models":[{"name":"models/gemini-2.5-flash"}]}"#);
    let settings = StudioSettings {
        environment_key: Some(secret("studio-key")),
        generic_api_key: None,
        api_base: String::from(DEFAULT_API_BASE),
    };
    let listed = get_models(&capture, None, None, &settings, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(listed, vec![String::from("gemini/gemini-2.5-flash")]);
    let captured = capture.take();
    assert_eq!(captured.method.as_str(), "GET");
    assert_eq!(
        captured.url.as_str(),
        "https://generativelanguage.googleapis.com/v1beta/models"
    );
    assert_eq!(
        super::header(&captured.headers, "x-goog-api-key"),
        "studio-key"
    );
    assert!(matches!(&captured.body, RequestBody::Empty));
}
