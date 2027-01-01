use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::operation::image_edit::{ImageEditCall as EditPort, ImageEditFiles};
use betterlite_core::operation::image_generation::ImageGenerationCall as GenerationPort;
use betterlite_http_fixture::reply::reply as http_reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::vertex::VertexEntry;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::image_edits::file::ImageEditFile;
use betterlite_provider::operation::OperationRequest;
use betterlite_provider::prepared::deployment::Deployment;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tower::ServiceExt as _;

use crate::api::audio_routes::AudioState;
use crate::api::audio_routes::production::ProductionCalls;
use crate::api::audio_routes::router as audio_router;
use crate::api::audio_routes::tests::support::{BodyPreparation, NoHooks};
use crate::api::image_routes::ImageCalls;
use crate::api::image_routes::operations::tests::offline_setup;
use crate::server::chat_setup::chat_executor;
use crate::server::chat_setup::provider_call::vertex_operation;
use crate::server::chat_setup::vertex_embedding::tests::test_vertex_mint;

const BOUNDARY: &str = "studio-media-boundary";
const GEMINI_IMAGE_REPLY: &str =
    r#"{"candidates":[{"content":{"parts":[{"inlineData":{"data":"aGk="}}]}}]}"#;
const COMPLETED_REPLY: &str = r#"{"status":"completed","steps":[{"type":"model_output","content":[{"type":"text","text":"hello"}]}]}"#;

fn config(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("the config loads")
}

fn executor(config: &Config) -> Arc<ChatExecutor> {
    Arc::new(
        chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(7))
            .expect("the executor builds"),
    )
}

fn answering(body: &str) -> Serving {
    serve(
        http_reply("200 OK", &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .expect("the fixture serves")
}

fn image_config(base: &str) -> String {
    format!(
        "model_list:\n  - model_name: studio-image\n    litellm_params:\n      model: gemini/gemini-2.5-flash-image\n      api_base: \"{base}\"\n      api_key: sk-upstream\n"
    )
}

fn audio_config(base: &str, model: &str) -> String {
    format!(
        "model_list:\n  - model_name: studio-audio\n    litellm_params:\n      model: {model}\n      api_base: \"{base}\"\n      api_key: sk-upstream\n"
    )
}

fn image_calls(source: &str) -> ImageCalls {
    let loaded = config(source);
    ImageCalls {
        executor: executor(&loaded),
        generation: offline_setup(&loaded, BTreeMap::new()),
    }
}

fn audio_application(source: &str) -> Router {
    let loaded = Arc::new(config(source));
    let calls = Arc::new(ProductionCalls {
        executor: executor(&loaded),
        vertex_mint: test_vertex_mint(),
        cache: Arc::default(),
    });
    audio_router(AudioState {
        config: Arc::clone(&loaded),
        user_model: None,
        calls,
        preparation: Arc::new(BodyPreparation),
        hooks: Arc::new(NoHooks),
        upload_closes: Arc::new(AtomicUsize::new(0)),
    })
}

fn transcription_body(model: &str) -> Vec<u8> {
    format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFF-wav\r\n--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n--{BOUNDARY}--\r\n"
    )
    .into_bytes()
}

fn transcription_request(model: &str) -> Request<Body> {
    Request::post("/v1/audio/transcriptions")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(transcription_body(model)))
        .expect("the request builds")
}

async fn transcription_text(application: Router, model: &str) -> JsonValue {
    let response = application
        .oneshot(transcription_request(model))
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    serde_json::from_slice(&bytes).expect("the answer is JSON")
}

#[test]
fn studio_chat_marks_the_beta_call_with_the_gemini_prefix() {
    let loaded = config(
        "model_list:\n  - model_name: flash\n    litellm_params:\n      model: gemini/gemini-2.5-flash\n      api_key: studio-key\n",
    );
    let chat = executor(&loaded);
    let deployment = chat
        .deployments
        .iter()
        .find(|row| row.model_group == "flash")
        .unwrap();
    let request: ChatRequest = serde_json::from_str(r#"{"model":"flash","messages":[]}"#).unwrap();
    let inputs = Deployment::from_chat(deployment);
    let Some(OperationRequest::VertexAi(operation)) =
        vertex_operation(&chat, deployment, &request, inputs.model)
    else {
        panic!("Studio chat must select the shared Vertex completion entry");
    };
    assert_eq!(operation.call.entry, VertexEntry::Beta);
    assert_eq!(operation.call.model, "gemini/gemini-2.5-flash");
    assert!(operation.call.api_key.is_some());
}

// the studio branch of the image generation route call posts the Gemini generateContent request
#[tokio::test]
async fn the_studio_image_generation_call_posts_generate_content() {
    let serving = answering(GEMINI_IMAGE_REPLY);
    let base = format!("http://{}", serving.address);
    let calls = image_calls(&image_config(&base));
    let deployment = calls
        .executor
        .deployments
        .iter()
        .find(|row| row.model_group == "studio-image")
        .expect("the deployment")
        .clone();
    let generated = GenerationPort::generate(&calls, deployment, "a lighthouse", &IndexMap::new())
        .await
        .expect("the generation");
    assert_eq!(generated.reply.data[0].b64_json.as_deref(), Some("aGk="));
    let sent = serving.finish().expect("the request");
    assert_eq!(
        sent.line,
        "POST /models/gemini-2.5-flash-image:generateContent HTTP/1.1"
    );
    assert!(
        sent.head
            .to_lowercase()
            .contains("x-goog-api-key: sk-upstream")
    );
}

// the studio branch of the image edit route call sends the image inline as image/gif
#[tokio::test]
async fn the_studio_image_edit_call_posts_generate_content() {
    let serving = answering(GEMINI_IMAGE_REPLY);
    let base = format!("http://{}", serving.address);
    let calls = image_calls(&image_config(&base));
    let deployment = calls
        .executor
        .deployments
        .iter()
        .find(|row| row.model_group == "studio-image")
        .expect("the deployment")
        .clone();
    let images = [ImageEditFile {
        content: b"GIF89a".to_vec(),
        name: None,
    }];
    let files = ImageEditFiles {
        image: Some(&images),
        mask: None,
    };
    let edited = EditPort::edit(
        &calls,
        deployment,
        Some("add a hat"),
        files,
        &IndexMap::new(),
    )
    .await
    .expect("the edit");
    assert_eq!(edited.reply.data[0].b64_json.as_deref(), Some("aGk="));
    let sent = serving.finish().expect("the request");
    assert_eq!(
        sent.line,
        "POST /models/gemini-2.5-flash-image:generateContent HTTP/1.1"
    );
    assert!(
        sent.head
            .to_lowercase()
            .contains("x-goog-api-key: sk-upstream")
    );
    assert!(sent.body.contains("\"mimeType\":\"image/gif\""));
    assert!(sent.body.contains("\"add a hat\""));
}

// litellm.image_edit takes a mask but never hands it to the provider handler, so the Gemini request carries none
#[tokio::test]
async fn the_studio_image_edit_call_drops_a_mask() {
    let serving = answering(GEMINI_IMAGE_REPLY);
    let base = format!("http://{}", serving.address);
    let calls = image_calls(&image_config(&base));
    let deployment = calls
        .executor
        .deployments
        .iter()
        .find(|row| row.model_group == "studio-image")
        .expect("the deployment")
        .clone();
    let images = [ImageEditFile {
        content: b"GIF89a".to_vec(),
        name: None,
    }];
    let masks = [ImageEditFile {
        content: b"mask-bytes".to_vec(),
        name: None,
    }];
    let files = ImageEditFiles {
        image: Some(&images),
        mask: Some(&masks),
    };
    let edited = EditPort::edit(
        &calls,
        deployment,
        Some("add a hat"),
        files,
        &IndexMap::new(),
    )
    .await
    .expect("the edit");
    assert_eq!(edited.reply.data[0].b64_json.as_deref(), Some("aGk="));
    let sent = serving.finish().expect("the request");
    assert!(!sent.body.contains("mask"));
    assert!(sent.body.contains("R0lGODlh"));
}

#[tokio::test]
async fn the_openai_transcription_call_sends_the_listed_model() {
    let serving = answering(r#"{"text":"hello"}"#);
    let base = format!("http://{}/v1", serving.address);
    let body = transcription_text(
        audio_application(&audio_config(&base, "openai/whisper-1")),
        "studio-audio",
    )
    .await;
    assert_eq!(
        body.pointer("/text").and_then(JsonValue::as_str),
        Some("hello")
    );
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/audio/transcriptions HTTP/1.1");
    assert!(sent.body.contains("whisper-1"));
}

#[tokio::test]
async fn the_studio_transcription_call_posts_an_interaction() {
    let serving = answering(COMPLETED_REPLY);
    let base = format!("http://{}", serving.address);
    let body = transcription_text(
        audio_application(&audio_config(&base, "gemini/gemini-2.5-flash")),
        "studio-audio",
    )
    .await;
    assert_eq!(
        body.pointer("/text").and_then(JsonValue::as_str),
        Some("hello")
    );
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1beta/interactions HTTP/1.1");
    assert!(sent.body.contains("\"model\":\"gemini-2.5-flash\""));
    assert!(
        sent.head
            .to_lowercase()
            .contains("x-goog-api-key: sk-upstream")
    );
}

#[tokio::test]
async fn a_rejected_studio_transcription_has_a_null_param_and_an_authentication_code() {
    let serving = serve(
        http_reply(
            "400 Bad Request",
            &[("content-type", "application/json")],
            r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key."}}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}", serving.address);
    let response = audio_application(&audio_config(&base, "gemini/gemini-2.5-flash"))
        .oneshot(transcription_request("studio-audio"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body.pointer("/error/param"), Some(&JsonValue::Null));
    assert_eq!(
        body.pointer("/error/code").and_then(JsonValue::as_str),
        Some("401")
    );
    assert_eq!(
        serving.finish().unwrap().line,
        "POST /v1beta/interactions HTTP/1.1"
    );
}
