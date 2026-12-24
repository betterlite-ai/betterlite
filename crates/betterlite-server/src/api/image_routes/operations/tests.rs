#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::operation::image_generation::{
    ImageGenerationCall as GenerationPort, ImageGenerationResult, ImageRouteFailure,
};
use betterlite_http_fixture::reply::reply as http_reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde_json::{Number, Value};
use tokio::sync::Mutex as AsyncMutex;

use crate::api::image_routes::ImageCalls;
use crate::routing::simple_shuffle::pick_deployment;
use crate::server::chat_setup::chat_executor;

use super::GenerationSetup;

const OPENAI_REPLY: &str = r#"{"created":7,"data":[{"url":"https://images.example/1.png"}]}"#;
const DASHSCOPE_REPLY: &str = r#"{"output":{"choices":[{"message":{"content":[{"image":"https://images.example/2.png"}]}}]}}"#;
const DASHSCOPE_PATH: &str = "/api/v1/services/aigc/multimodal-generation/generation";
const STABILITY_REPLY: &str = r#"{"image":"aGVsbG8=","finish_reason":"SUCCESS","seed":1}"#;

// the route's setup with no secret manager, so every secret read answers from the given environment
pub(crate) fn offline_setup(
    config: &Config,
    environment: BTreeMap<String, String>,
) -> GenerationSetup {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment)),
    };
    GenerationSetup::new(config, BTreeMap::new(), secrets)
}

fn loaded(model: &str, base: Option<&str>, key: Option<&str>) -> Config {
    let base_line = base.map_or_else(String::new, |base| format!("      api_base: \"{base}\"\n"));
    let key_line = key.map_or_else(String::new, |key| format!("      api_key: {key}\n"));
    let source = format!(
        "model_list:\n  - model_name: image-model\n    litellm_params:\n      model: {model}\n{base_line}{key_line}"
    );
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .expect("the config loads")
}

fn calls(config: &Config, environment: BTreeMap<String, String>) -> ImageCalls {
    let executor = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(7))
        .expect("the executor builds");
    ImageCalls {
        executor: Arc::new(executor),
        generation: offline_setup(config, environment),
    }
}

// the route's setup over a secret manager that answers the given names and records every name it is asked for
fn recorded(config: &Config, answers: &[(&str, &str)]) -> (ImageCalls, Arc<RecordingReader>) {
    let reader = Arc::new(RecordingReader::default());
    reader.answers.lock().unwrap().extend(
        answers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let executor = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(7))
        .expect("the executor builds");
    let route = ImageCalls {
        executor: Arc::new(executor),
        generation: GenerationSetup::new(config, BTreeMap::new(), secrets),
    };
    (route, reader)
}

fn reads(reader: &RecordingReader) -> Vec<String> {
    reader.reads.lock().unwrap().clone()
}

fn answering(body: &str) -> Serving {
    serve(
        http_reply("200 OK", &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .expect("the fixture serves")
}

async fn generated(
    calls: &ImageCalls,
    optional: &IndexMap<String, Json>,
) -> Result<ImageGenerationResult, ImageRouteFailure> {
    let deployment = pick_deployment(&calls.executor, "image-model")
        .expect("the deployment")
        .clone();
    GenerationPort::generate(calls, deployment, "a lighthouse", optional).await
}

fn sized(size: &str) -> IndexMap<String, Json> {
    IndexMap::from([
        (String::from("n"), Json::Number(Number::from(1_u8))),
        (String::from("size"), Json::Text(size.to_owned())),
    ])
}

fn body(text: &str) -> Value {
    serde_json::from_str(text).expect("the request body is JSON")
}

// openai_chat_completions.image_generation still posts the SDK body to the deployment's base
#[tokio::test]
async fn route_openai_deployment_sends_the_sdk_request() {
    let serving = answering(OPENAI_REPLY);
    let base = format!("http://{}/v1", serving.address);
    let route = calls(
        &loaded("openai/dall-e-2", Some(&base), Some("sk-openai")),
        BTreeMap::new(),
    );
    let answer = generated(&route, &sized("256x256"))
        .await
        .expect("the generation");
    let expected: Json = serde_json::from_value(body(OPENAI_REPLY)).expect("the reply is JSON");
    assert_eq!(answer.body, expected);
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/images/generations HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer sk-openai")
    );
    let request = body(&sent.body);
    assert_eq!(request["model"], "dall-e-2");
    assert_eq!(request["prompt"], "a lighthouse");
    assert_eq!(request["size"], "256x256");
}

// a null prompt still reaches the SDK body as null
#[tokio::test]
async fn route_openai_deployment_sends_a_null_prompt_as_given() {
    let serving = answering(OPENAI_REPLY);
    let base = format!("http://{}/v1", serving.address);
    let route = calls(
        &loaded("openai/dall-e-2", Some(&base), Some("sk-openai")),
        BTreeMap::new(),
    );
    let optional = IndexMap::from([(String::from("prompt"), Json::Null)]);
    generated(&route, &optional).await.expect("the generation");
    let request = body(&serving.finish().expect("the request").body);
    assert!(request["prompt"].is_null());
}

// DashScope's multimodal body with its size mapping and Bearer the deployment key, at the base as written
#[tokio::test]
async fn route_dashscope_deployment_posts_the_multimodal_body() {
    let serving = answering(DASHSCOPE_REPLY);
    let base = format!("http://{}{DASHSCOPE_PATH}", serving.address);
    let route = calls(
        &loaded("dashscope/qwen-image-plus", Some(&base), Some("sk-dash")),
        BTreeMap::new(),
    );
    let answer = generated(&route, &sized("1024x1024"))
        .await
        .expect("the generation");
    assert_eq!(
        answer.reply.data[0].url.as_deref(),
        Some("https://images.example/2.png")
    );
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, format!("POST {DASHSCOPE_PATH} HTTP/1.1"));
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer sk-dash")
    );
    let request = body(&sent.body);
    assert_eq!(request["model"], "qwen-image-plus");
    assert_eq!(
        request["input"]["messages"][0]["content"][0]["text"],
        "a lighthouse"
    );
    assert_eq!(request["parameters"]["size"], "1024*1024");
}

// with no key the QwenCloud config asks for QWENCLOUD_API_KEY first and DASHSCOPE_API_KEY only when that is unset
#[rstest]
#[case::brand_key(&[("QWENCLOUD_API_KEY", "sk-brand"), ("DASHSCOPE_API_KEY", "sk-dash")][..], "sk-brand", &["QWENCLOUD_API_KEY"][..])]
#[case::dashscope_key(&[("DASHSCOPE_API_KEY", "sk-dash")][..], "sk-dash", &["QWENCLOUD_API_KEY", "DASHSCOPE_API_KEY"][..])]
#[tokio::test]
async fn route_qwencloud_deployment_reads_the_key_chain(
    #[case] answers: &[(&str, &str)],
    #[case] expected: &str,
    #[case] asked: &[&str],
) {
    let serving = answering(DASHSCOPE_REPLY);
    let base = format!("http://{}{DASHSCOPE_PATH}", serving.address);
    let (route, reader) = recorded(
        &loaded("qwencloud/qwen-image-plus", Some(&base), None),
        answers,
    );
    generated(&route, &IndexMap::new())
        .await
        .expect("the generation");
    let sent = serving.finish().expect("the request");
    let header = format!("authorization: bearer {expected}");
    assert!(sent.head.to_lowercase().contains(&header));
    // the deployment's base is an image base, so the image base secret is never read
    assert_eq!(reads(&reader), asked);
}

// with neither key set the brand's own ValueError answers and nothing is sent
#[tokio::test]
async fn route_qwencloud_deployment_without_a_key_raises_the_brand_message() {
    let route = calls(
        &loaded(
            "qwencloud/qwen-image-plus",
            Some("http://127.0.0.1:9"),
            None,
        ),
        BTreeMap::new(),
    );
    let Err(failure) = generated(&route, &IndexMap::new()).await else {
        panic!("no key is set");
    };
    assert!(
        failure.message.contains("QWENCLOUD_API_KEY"),
        "{}",
        failure.message
    );
}

// ModelScope takes the OpenAI arm with ModelScope's own mapped params
#[tokio::test]
async fn route_modelscope_deployment_posts_the_openai_shape() {
    let serving = answering(OPENAI_REPLY);
    let base = format!("http://{}/v1", serving.address);
    let route = calls(
        &loaded(
            "modelscope/Qwen/Qwen-Image",
            Some(&base),
            Some("sk-modelscope"),
        ),
        BTreeMap::new(),
    );
    generated(&route, &sized("1024x1024"))
        .await
        .expect("the generation");
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/images/generations HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer sk-modelscope")
    );
    let request = body(&sent.body);
    assert_eq!(request["model"], "Qwen/Qwen-Image");
    assert_eq!(request["n"], 1);
}

// with neither key nor base on the deployment, get_llm_provider asks for MODELSCOPE_API_BASE and then MODELSCOPE_API_KEY
#[tokio::test]
async fn route_modelscope_deployment_reads_its_base_and_key_at_the_call() {
    let serving = answering(OPENAI_REPLY);
    let base = format!("http://{}/v1", serving.address);
    let answers = [
        ("MODELSCOPE_API_BASE", base.as_str()),
        ("MODELSCOPE_API_KEY", "sk-vault"),
    ];
    let (route, reader) = recorded(&loaded("modelscope/Qwen/Qwen-Image", None, None), &answers);
    generated(&route, &IndexMap::new())
        .await
        .expect("the generation");
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/images/generations HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer sk-vault")
    );
    assert_eq!(
        reads(&reader),
        ["MODELSCOPE_API_BASE", "MODELSCOPE_API_KEY"]
    );
}

// a deployment that sets its own key and base sends them and asks the secret manager for neither
#[tokio::test]
async fn route_modelscope_deployment_with_its_own_key_reads_nothing() {
    let serving = answering(OPENAI_REPLY);
    let base = format!("http://{}/v1", serving.address);
    let config = loaded("modelscope/Qwen/Qwen-Image", Some(&base), Some("sk-own"));
    let (route, reader) = recorded(&config, &[("MODELSCOPE_API_KEY", "sk-vault")]);
    generated(&route, &IndexMap::new())
        .await
        .expect("the generation");
    let sent = serving.finish().expect("the request");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer sk-own")
    );
    assert!(reads(&reader).is_empty());
}

// with no key or base of its own the Stability config reads STABILITY_API_KEY, then STABILITY_API_BASE, and posts a form
#[tokio::test]
async fn route_stability_deployment_reads_its_key_and_base_and_posts_a_form() {
    let serving = answering(STABILITY_REPLY);
    let base = format!("http://{}", serving.address);
    let config = loaded("stability/sd3.5-large", None, None);
    let answers = [
        ("STABILITY_API_KEY", "sk-stab"),
        ("STABILITY_API_BASE", base.as_str()),
    ];
    let (route, reader) = recorded(&config, &answers);
    let answer = generated(&route, &sized("1024x1024"))
        .await
        .expect("the generation");
    assert_eq!(answer.reply.data[0].b64_json.as_deref(), Some("aGVsbG8="));
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v2beta/stable-image/generate/sd3 HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer sk-stab"), "{head}");
    assert!(head.contains("content-type: multipart/form-data"), "{head}");
    let prompt = "name=\"prompt\"\r\n\r\na lighthouse";
    assert!(sent.body.contains(prompt), "{}", sent.body);
    let ratio = "name=\"aspect_ratio\"\r\n\r\n1:1";
    assert!(sent.body.contains(ratio), "{}", sent.body);
    assert_eq!(reads(&reader), ["STABILITY_API_KEY", "STABILITY_API_BASE"]);
}

// without STABILITY_API_KEY the config's ValueError answers before the base is read or anything is sent
#[tokio::test]
async fn route_stability_deployment_without_a_key_raises_before_the_base_read() {
    let (route, reader) = recorded(&loaded("stability/sd3.5-large", None, None), &[]);
    let Err(failure) = generated(&route, &IndexMap::new()).await else {
        panic!("no key is set");
    };
    assert!(
        failure.message.contains("STABILITY_API_KEY"),
        "{}",
        failure.message
    );
    assert_eq!(reads(&reader), ["STABILITY_API_KEY"]);
}

// a tag whose arm the route does not have yet answers LiteLLM's not-supported ValueError before any send
#[tokio::test]
async fn route_recraft_deployment_answers_not_supported() {
    let route = calls(
        &loaded(
            "recraft/recraftv3",
            Some("http://127.0.0.1:9"),
            Some("sk-recraft"),
        ),
        BTreeMap::new(),
    );
    let Err(failure) = generated(&route, &IndexMap::new()).await else {
        panic!("recraft is not wired");
    };
    assert!(
        failure
            .message
            .contains("image generation config is not supported for recraft"),
        "{}",
        failure.message
    );
}
