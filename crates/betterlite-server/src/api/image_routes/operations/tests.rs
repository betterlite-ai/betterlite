#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::Config;
use betterlite_config::types::ProxyTrust;
use betterlite_core::operation::image_generation::{
    ImageGenerationCall as GenerationPort, ImageGenerationResult, ImageRouteFailure,
};
use betterlite_http::proxy::ProxiedClient;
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
use serde_json::Number;
use tokio::sync::Mutex as AsyncMutex;

use crate::api::image_routes::ImageCalls;
use crate::routing::simple_shuffle::pick_deployment;
use crate::server::chat_setup::chat_executor;

use super::GenerationSetup;

const OPENAI_REPLY: &str = r#"{"created":7,"data":[{"url":"https://images.example/1.png"}]}"#;
// the SDK's model_dump of OPENAI_REPLY, which the route answers: every declared field the reply left out is null
const OPENAI_ANSWER: &str = r#"{"created":7,"data":[{"url":"https://images.example/1.png","b64_json":null,"revised_prompt":null}],"background":null,"output_format":null,"quality":null,"size":null,"usage":null}"#;
const DASHSCOPE_REPLY: &str = r#"{"output":{"choices":[{"message":{"content":[{"image":"https://images.example/2.png"}]}}]}}"#;
const DASHSCOPE_PATH: &str = "/api/v1/services/aigc/multimodal-generation/generation";
pub(crate) const STABILITY_REPLY: &str =
    r#"{"image":"aGVsbG8=","finish_reason":"SUCCESS","seed":1}"#;
const AZURE_REPLY: &str = r#"{"created":7,"data":[{"url":"https://images.example/3.png"}]}"#;
const TITAN_REPLY: &str = r#"{"images":["aGVsbG8="]}"#;
const RECRAFT_REPLY: &str = r#"{"data":[{"url":"https://images.example/4.png"}]}"#;
// a submission whose polling URL is plain http on a host outside bfl.ai
const BFL_SUBMITTED: &str =
    r#"{"id":"task-1","polling_url":"http://127.0.0.1:9/v1/get_result?id=task-1"}"#;
const AIML_REPLY: &str = r#"{"data":[{"url":"https://images.example/5.png"}]}"#;
const FAL_REPLY: &str = r#"{"images":[{"url":"https://images.example/6.png","width":512,"height":256,"content_type":"image/png"}],"seed":3}"#;

// the route's setup with no secret manager, so every secret read answers from the given environment
pub(crate) fn offline_setup(
    config: &Config,
    environment: BTreeMap<String, String>,
) -> GenerationSetup {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment)),
    };
    GenerationSetup::new(config, BTreeMap::new(), secrets, offline_chain())
}

// a chain over an empty environment: the route tests send a bearer key, so it never resolves anything
fn offline_chain() -> AwsCredentialChain {
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("the policy");
    let client = ProxiedClient::outbound(&Arc::new(policy)).expect("the client");
    let secrets = Arc::new(SecretLookup::environment_only());
    AwsCredentialChain::from_environment(BTreeMap::new(), &client, secrets).expect("the chain")
}

pub(crate) fn loaded(model: &str, base: Option<&str>, key: Option<&str>) -> Config {
    let base_line = base.map_or_else(String::new, |given| {
        format!("      api_base: \"{given}\"\n")
    });
    let key_line = key.map_or_else(String::new, |given| format!("      api_key: {given}\n"));
    parsed(&format!(
        "model_list:\n  - model_name: image-model\n    litellm_params:\n      model: {model}\n{base_line}{key_line}"
    ))
}

pub(crate) fn parsed(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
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
pub(crate) fn recorded(
    config: &Config,
    answers: &[(&str, &str)],
) -> (ImageCalls, Arc<RecordingReader>) {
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
        generation: GenerationSetup::new(config, BTreeMap::new(), secrets, offline_chain()),
    };
    (route, reader)
}

pub(crate) fn reads(reader: &RecordingReader) -> Vec<String> {
    reader.reads.lock().unwrap().clone()
}

pub(crate) fn answering(body: &str) -> Serving {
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

pub(crate) fn body(text: &str) -> Json {
    serde_json::from_str(text).expect("the request body is JSON")
}

// the sent body's value at a path of object keys and list positions, compared with the expected JSON text
fn assert_field(request: &Json, path: &[&str], expected: &str) {
    let mut current = request;
    for segment in path {
        current = match current {
            Json::Object(entries) => &entries[*segment],
            Json::List(items) => &items[segment.parse::<usize>().expect("a list position")],
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) => {
                panic!("{segment} of {path:?} is not inside an object or a list")
            }
        };
    }
    assert_eq!(current, &body(expected), "{path:?}");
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
    assert_eq!(answer.body, body(OPENAI_ANSWER));
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/images/generations HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer sk-openai")
    );
    let request = body(&sent.body);
    assert_field(&request, &["model"], r#""dall-e-2""#);
    assert_field(&request, &["prompt"], r#""a lighthouse""#);
    assert_field(&request, &["size"], r#""256x256""#);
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
    assert_field(&request, &["prompt"], "null");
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
    assert_field(&request, &["model"], r#""qwen-image-plus""#);
    assert_field(
        &request,
        &["input", "messages", "0", "content", "0", "text"],
        r#""a lighthouse""#,
    );
    assert_field(&request, &["parameters", "size"], r#""1024*1024""#);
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
    assert_field(&request, &["model"], r#""Qwen/Qwen-Image""#);
    assert_field(&request, &["n"], "1");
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
async fn route_openrouter_deployment_answers_not_supported() {
    let route = calls(
        &loaded(
            "openrouter/google/gemini-2.5-flash-image",
            Some("http://127.0.0.1:9"),
            Some("sk-openrouter"),
        ),
        BTreeMap::new(),
    );
    let Err(failure) = generated(&route, &IndexMap::new()).await else {
        panic!("openrouter is not wired");
    };
    assert!(
        failure
            .message
            .contains("image generation config is not supported for openrouter"),
        "{}",
        failure.message
    );
}

// AzureChatCompletion.image_generation posts to the deployment's dated path with the key in api-key and no model in the body
#[tokio::test]
async fn route_azure_deployment_posts_to_the_dated_deployment_path() {
    let serving = answering(AZURE_REPLY);
    let config = parsed(&format!(
        "model_list:\n  - model_name: image-model\n    litellm_params:\n      model: azure/dall-e-3\n      api_base: \"http://{}\"\n      api_key: azure-key\n      api_version: \"2024-02-01\"\n",
        serving.address
    ));
    let route = calls(&config, BTreeMap::new());
    let answer = generated(&route, &sized("1024x1024"))
        .await
        .expect("the generation");
    assert_eq!(
        answer.reply.data[0].url.as_deref(),
        Some("https://images.example/3.png")
    );
    let sent = serving.finish().expect("the request");
    assert_eq!(
        sent.line,
        "POST /openai/deployments/dall-e-3/images/generations?api-version=2024-02-01 HTTP/1.1"
    );
    let head = sent.head.to_lowercase();
    assert!(head.contains("api-key: azure-key"), "{head}");
    let request = body(&sent.body);
    assert_field(&request, &["prompt"], r#""a lighthouse""#);
    assert_field(&request, &["size"], r#""1024x1024""#);
    let Json::Object(entries) = &request else {
        panic!("the body is an object");
    };
    assert!(!entries.contains_key("model"), "{entries:?}");
}

// a bearer key skips SigV4: the Titan body goes to the base's invoke path with Bearer the deployment key
#[tokio::test]
async fn route_bedrock_deployment_invokes_the_model_with_its_bearer_key() {
    let serving = answering(TITAN_REPLY);
    let base = format!("http://{}", serving.address);
    let config = loaded(
        "bedrock/amazon.titan-image-generator-v1",
        Some(&base),
        Some("bedrock-key"),
    );
    let route = calls(&config, BTreeMap::new());
    let answer = generated(&route, &sized("1024x1024"))
        .await
        .expect("the generation");
    assert_eq!(answer.reply.data[0].b64_json.as_deref(), Some("aGVsbG8="));
    let sent = serving.finish().expect("the request");
    assert_eq!(
        sent.line,
        "POST /model/amazon.titan-image-generator-v1/invoke HTTP/1.1"
    );
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer bedrock-key"), "{head}");
    let request = body(&sent.body);
    assert_field(&request, &["taskType"], r#""TEXT_IMAGE""#);
    assert_field(
        &request,
        &["textToImageParams", "text"],
        r#""a lighthouse""#,
    );
    assert_field(&request, &["imageGenerationConfig", "width"], "1024");
    assert_field(&request, &["imageGenerationConfig", "numberOfImages"], "1");
}

// with no key or base of its own the Runway config reads RUNWAYML_API_SECRET, then RUNWAYML_API_BASE, and creates the task; a reply without a task id is the poll's ValueError
#[tokio::test]
async fn route_runway_deployment_creates_the_task_and_needs_its_id() {
    let serving = answering("{}");
    let base = format!("http://{}", serving.address);
    let answers = [
        ("RUNWAYML_API_SECRET", "sk-runway"),
        ("RUNWAYML_API_BASE", base.as_str()),
    ];
    let (route, reader) = recorded(&loaded("runwayml/gen4_image", None, None), &answers);
    // RunwayML supports only size, so n would be refused before the send
    let optional = IndexMap::from([(String::from("size"), Json::Text("1024x1024".to_owned()))]);
    let Err(failure) = generated(&route, &optional).await else {
        panic!("the create reply has no task id");
    };
    assert!(
        failure
            .message
            .contains("RunwayML response missing task ID"),
        "{}",
        failure.message
    );
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/text_to_image HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer sk-runway"), "{head}");
    assert!(head.contains("x-runway-version: "), "{head}");
    let request = body(&sent.body);
    assert_field(&request, &["model"], r#""gen4_image""#);
    assert_field(&request, &["promptText"], r#""a lighthouse""#);
    assert_field(&request, &["ratio"], r#""1024:1024""#);
    assert_eq!(reads(&reader), ["RUNWAYML_API_SECRET", "RUNWAYML_API_BASE"]);
}

// with no key of its own the Recraft config reads RECRAFT_API_KEY and posts the prompt, the model and the mapped params
#[tokio::test]
async fn route_recraft_deployment_posts_its_body_with_the_secret_key() {
    let serving = answering(RECRAFT_REPLY);
    let base = format!("http://{}", serving.address);
    let config = loaded("recraft/recraftv3", Some(&base), None);
    let (route, reader) = recorded(&config, &[("RECRAFT_API_KEY", "sk-recraft")]);
    let answer = generated(&route, &sized("1024x1024"))
        .await
        .expect("the generation");
    assert_eq!(
        answer.reply.data[0].url.as_deref(),
        Some("https://images.example/4.png")
    );
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/images/generations HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer sk-recraft"), "{head}");
    let request = body(&sent.body);
    assert_field(&request, &["model"], r#""recraftv3""#);
    assert_field(&request, &["prompt"], r#""a lighthouse""#);
    assert_field(&request, &["size"], r#""1024x1024""#);
    assert_field(&request, &["n"], "1");
    // the deployment's base stands, so RECRAFT_API_BASE is never read
    assert_eq!(reads(&reader), ["RECRAFT_API_KEY"]);
}

// a deployment key skips RECRAFT_API_KEY, and without a base of its own the config posts to RECRAFT_API_BASE
#[tokio::test]
async fn route_recraft_deployment_reads_its_base_at_the_call() {
    let serving = answering(RECRAFT_REPLY);
    let base = format!("http://{}", serving.address);
    let answers = [("RECRAFT_API_BASE", base.as_str())];
    let config = loaded("recraft/recraftv3", None, Some("sk-own"));
    let (route, reader) = recorded(&config, &answers);
    generated(&route, &IndexMap::new())
        .await
        .expect("the generation");
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/images/generations HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer sk-own"), "{head}");
    assert_eq!(reads(&reader), ["RECRAFT_API_BASE"]);
}

// without RECRAFT_API_KEY the config's ValueError answers before the base is read or anything is sent
#[tokio::test]
async fn route_recraft_deployment_without_a_key_raises_before_the_base_read() {
    let (route, reader) = recorded(&loaded("recraft/recraftv3", None, None), &[]);
    let Err(failure) = generated(&route, &IndexMap::new()).await else {
        panic!("no key is set");
    };
    assert!(
        failure.message.contains("RECRAFT_API_KEY is not set"),
        "{}",
        failure.message
    );
    assert_eq!(reads(&reader), ["RECRAFT_API_KEY"]);
}

// the deployment's own key and base never reach the BFL handler, so it posts with BFL_API_KEY to BFL_API_BASE and refuses a polling URL outside bfl.ai
#[tokio::test]
async fn route_bfl_deployment_submits_and_refuses_an_untrusted_poll() {
    let serving = answering(BFL_SUBMITTED);
    let base = format!("http://{}", serving.address);
    let config = loaded(
        "black_forest_labs/flux-pro-1.1",
        Some("http://127.0.0.1:9"),
        Some("sk-ignored"),
    );
    let answers = [("BFL_API_KEY", "bfl-key"), ("BFL_API_BASE", base.as_str())];
    let (route, reader) = recorded(&config, &answers);
    let Err(failure) = generated(&route, &sized("1792x1024")).await else {
        panic!("the polling URL is not trusted");
    };
    assert!(
        failure.message.contains("Rejected polling URL"),
        "{}",
        failure.message
    );
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/flux-pro-1.1 HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("x-key: bfl-key"), "{head}");
    let request = body(&sent.body);
    assert_field(&request, &["prompt"], r#""a lighthouse""#);
    assert_field(&request, &["width"], "1792");
    assert_field(&request, &["height"], "1024");
    // a non-ultra model drops n, since one image is BFL's default
    let Json::Object(entries) = &request else {
        panic!("the body is an object");
    };
    assert!(!entries.contains_key("n"), "{entries:?}");
    assert_eq!(reads(&reader), ["BFL_API_KEY", "BFL_API_BASE"]);
}

// without a key of its own the BFL arm reads BFL_API_KEY, then BLACK_FOREST_LABS_API_KEY, and then BFL_API_BASE
#[tokio::test]
async fn route_bfl_deployment_reads_the_key_chain_and_the_base() {
    let serving = answering(BFL_SUBMITTED);
    let base = format!("http://{}", serving.address);
    let answers = [
        ("BLACK_FOREST_LABS_API_KEY", "bfl-vault"),
        ("BFL_API_BASE", base.as_str()),
    ];
    let config = loaded("black_forest_labs/flux-dev", None, None);
    let (route, reader) = recorded(&config, &answers);
    let Err(_untrusted) = generated(&route, &IndexMap::new()).await else {
        panic!("the polling URL is not trusted");
    };
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/flux-dev HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("x-key: bfl-vault"), "{head}");
    assert_eq!(
        reads(&reader),
        ["BFL_API_KEY", "BLACK_FOREST_LABS_API_KEY", "BFL_API_BASE"]
    );
}

// with no key at all the BFL config raises its missing-key error before the base is read or anything is sent
#[tokio::test]
async fn route_bfl_deployment_without_a_key_raises_before_the_base_read() {
    let config = loaded("black_forest_labs/flux-dev", None, None);
    let (route, reader) = recorded(&config, &[]);
    let Err(failure) = generated(&route, &IndexMap::new()).await else {
        panic!("no key is set");
    };
    assert!(
        failure.message.contains("BFL_API_KEY is not set"),
        "{}",
        failure.message
    );
    assert_eq!(reads(&reader), ["BFL_API_KEY", "BLACK_FOREST_LABS_API_KEY"]);
}

// without a key of its own the AIML config reads AIML_API_KEY, then AIMLAPI_KEY, and posts the Flux body to the base without its /v1
#[tokio::test]
async fn route_aiml_deployment_posts_the_flux_body_with_the_secret_key() {
    let serving = answering(AIML_REPLY);
    let base = format!("http://{}/v1", serving.address);
    let config = loaded("aiml/flux/dev", Some(&base), None);
    let (route, reader) = recorded(&config, &[("AIMLAPI_KEY", "sk-aiml")]);
    let answer = generated(&route, &sized("1024x768"))
        .await
        .expect("the generation");
    assert_eq!(
        answer.reply.data[0].url.as_deref(),
        Some("https://images.example/5.png")
    );
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/images/generations HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer sk-aiml"), "{head}");
    let request = body(&sent.body);
    assert_field(&request, &["model"], r#""flux/dev""#);
    assert_field(&request, &["prompt"], r#""a lighthouse""#);
    assert_field(&request, &["num_images"], "1");
    assert_field(&request, &["image_size"], r#"{"width":1024,"height":768}"#);
    assert_eq!(reads(&reader), ["AIML_API_KEY", "AIMLAPI_KEY"]);
}

// an openai/ model keeps the OpenAI names, and the deployment's own key reads no secret
#[tokio::test]
async fn route_aiml_openai_style_model_keeps_the_openai_names() {
    let serving = answering(AIML_REPLY);
    let base = format!("http://{}", serving.address);
    let config = loaded("aiml/openai/gpt-image-1", Some(&base), Some("sk-own"));
    let (route, reader) = recorded(&config, &[]);
    generated(&route, &sized("1024x1024"))
        .await
        .expect("the generation");
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/images/generations HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer sk-own"), "{head}");
    let request = body(&sent.body);
    assert_field(&request, &["model"], r#""openai/gpt-image-1""#);
    assert_field(&request, &["n"], "1");
    assert_field(&request, &["size"], r#""1024x1024""#);
    assert!(reads(&reader).is_empty());
}

// with neither key the AIML config raises its ValueError before anything is sent
#[tokio::test]
async fn route_aiml_deployment_without_a_key_raises_before_the_send() {
    let config = loaded("aiml/flux/dev", Some("http://127.0.0.1:9"), None);
    let (route, reader) = recorded(&config, &[]);
    let Err(failure) = generated(&route, &IndexMap::new()).await else {
        panic!("no key is set");
    };
    assert!(
        failure
            .message
            .contains("AIML_API_KEY or AIMLAPI_KEY is not set"),
        "{}",
        failure.message
    );
    assert_eq!(reads(&reader), ["AIML_API_KEY", "AIMLAPI_KEY"]);
}

// CometAPI maps through its own config and then takes the OpenAI arm, posting the SDK body with the deployment key
#[tokio::test]
async fn route_cometapi_deployment_posts_the_sdk_body() {
    let serving = answering(OPENAI_REPLY);
    let base = format!("http://{}/v1", serving.address);
    let route = calls(
        &loaded("cometapi/dall-e-3", Some(&base), Some("sk-comet")),
        BTreeMap::new(),
    );
    let mut optional = sized("1024x1024");
    optional.insert(String::from("style"), Json::Text(String::from("vivid")));
    let answer = generated(&route, &optional).await.expect("the generation");
    assert_eq!(answer.body, body(OPENAI_ANSWER));
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/images/generations HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer sk-comet"), "{head}");
    let request = body(&sent.body);
    assert_field(&request, &["model"], r#""dall-e-3""#);
    assert_field(&request, &["style"], r#""vivid""#);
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

// XInferenceImageGenerationConfig lists n, response_format and size only, so a quality is refused before the send
#[tokio::test]
async fn route_xinference_deployment_refuses_an_option_its_config_lacks() {
    let route = calls(
        &loaded(
            "xinference/test-image",
            Some("http://127.0.0.1:9/v1"),
            Some("sk-xinference"),
        ),
        BTreeMap::new(),
    );
    let optional = IndexMap::from([(String::from("quality"), Json::Text(String::from("hd")))]);
    let Err(failure) = generated(&route, &optional).await else {
        panic!("xinference has no quality");
    };
    assert!(
        failure
            .message
            .contains("quality is not supported by xinference"),
        "{}",
        failure.message
    );
}

// FalAIImageGenerationConfig names no endpoint, so a generic model posts to the base itself with FAL_AI_API_KEY in a Key header
#[tokio::test]
async fn route_fal_generic_deployment_posts_to_the_base_with_the_secret_key() {
    let serving = answering(FAL_REPLY);
    let base = format!("http://{}", serving.address);
    let config = loaded("fal_ai/fal-ai/some-model", Some(&base), None);
    let (route, reader) = recorded(&config, &[("FAL_AI_API_KEY", "sk-fal")]);
    let answer = generated(&route, &sized("1024x1024"))
        .await
        .expect("the generation");
    let image = &answer.reply.data[0];
    assert_eq!(image.url.as_deref(), Some("https://images.example/6.png"));
    let fields = image
        .provider_specific_fields
        .as_ref()
        .expect("the Fal fields");
    assert_eq!(
        fields["content_type"],
        Json::Text(String::from("image/png"))
    );
    assert_field(
        &answer.body,
        &["data", "0", "provider_specific_fields", "width"],
        "512",
    );
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST / HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: key sk-fal"), "{head}");
    let request = body(&sent.body);
    assert_field(&request, &["prompt"], r#""a lighthouse""#);
    assert_field(&request, &["n"], "1");
    assert_field(&request, &["size"], r#""1024x1024""#);
    // the deployment's base stands, so FAL_AI_API_BASE is never read
    assert_eq!(reads(&reader), ["FAL_AI_API_KEY"]);
}

// a deployment key skips FAL_AI_API_KEY, and the flux-pro ultra profile posts its aspect ratio to its endpoint under FAL_AI_API_BASE
#[tokio::test]
async fn route_fal_flux_ultra_deployment_reads_its_base_and_maps_the_size() {
    let serving = answering(FAL_REPLY);
    let base = format!("http://{}", serving.address);
    let answers = [("FAL_AI_API_BASE", base.as_str())];
    let config = loaded("fal_ai/fal-ai/flux-pro/v1.1-ultra", None, Some("sk-own"));
    let (route, reader) = recorded(&config, &answers);
    generated(&route, &sized("1792x1024"))
        .await
        .expect("the generation");
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /fal-ai/flux-pro/v1.1-ultra HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: key sk-own"), "{head}");
    let request = body(&sent.body);
    assert_field(&request, &["aspect_ratio"], r#""16:9""#);
    assert_field(&request, &["num_images"], "1");
    assert_eq!(reads(&reader), ["FAL_AI_API_BASE"]);
}

// the markers are tested in source order, so the earlier profile's endpoint wins over the model's last path part
#[rstest]
#[case::gpt_image_before_recraft(
    "fal_ai/openai/gpt-image-2/recraft",
    "/openai/gpt-image-2/recraft"
)]
#[case::recraft_before_flux_pro(
    "fal_ai/fal-ai/recraft/flux-pro",
    "/fal-ai/recraft/v3/text-to-image"
)]
#[case::schnell("fal_ai/fal-ai/flux/schnell", "/fal-ai/flux/schnell")]
#[case::stable_diffusion(
    "fal_ai/fal-ai/stable-diffusion-v35-medium",
    "/fal-ai/stable-diffusion-v35-medium"
)]
#[tokio::test]
async fn route_fal_deployment_posts_to_the_picked_profile(#[case] model: &str, #[case] path: &str) {
    let serving = answering(FAL_REPLY);
    let base = format!("http://{}", serving.address);
    let route = calls(&loaded(model, Some(&base), Some("sk-fal")), BTreeMap::new());
    generated(&route, &sized("1024x1024"))
        .await
        .expect("the generation");
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, format!("POST {path} HTTP/1.1"));
}

// without FAL_AI_API_KEY the config's ValueError answers before the base is read or anything is sent
#[tokio::test]
async fn route_fal_deployment_without_a_key_raises_before_the_base_read() {
    let (route, reader) = recorded(&loaded("fal_ai/fal-ai/flux/dev", None, None), &[]);
    let Err(failure) = generated(&route, &IndexMap::new()).await else {
        panic!("no key is set");
    };
    assert!(
        failure.message.contains("FAL_AI_API_KEY is not set"),
        "{}",
        failure.message
    );
    assert_eq!(reads(&reader), ["FAL_AI_API_KEY"]);
}
