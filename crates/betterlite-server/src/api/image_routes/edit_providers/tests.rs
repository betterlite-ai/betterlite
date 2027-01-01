#![cfg(test)]

use std::time::Duration;

use betterlite_core::api::fal::edit::error::FalEditError;
use betterlite_core::api::fal::images::error::FalImageError;
use betterlite_core::api::image_edit_call::error::ImageEditError;
use betterlite_core::operation::image_edit::{
    ImageEditCall as EditPort, ImageEditFiles, ImageEditResult,
};
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_http_fixture::reply::reply as http_reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::{ImageHeaders, ImageParams};
use betterlite_openai::image_edits::file::ImageEditFile;
use chrono::DateTime;
use rstest::rstest;
use serde_json::Number;

use super::RecordingClient;
use super::fal::FalCallError;
use crate::api::image_routes::ImageCalls;
use crate::api::image_routes::operations::tests::{
    STABILITY_REPLY, answering, body, loaded, parsed, reads, recorded,
};
use crate::api::image_routes::provider::Attempt;
use crate::app::inference::attempt_metadata::tests::logging;

const OPENAI_REPLY: &str = r#"{"created":7,"data":[{"b64_json":"aGVsbG8="}],"usage":{"input_tokens":2,"input_tokens_details":{"image_tokens":1,"text_tokens":1},"output_tokens":1,"total_tokens":3}}"#;
const OPENAI_ANSWER: &str = r#"{"created":7,"data":[{"b64_json":"aGVsbG8=","revised_prompt":null,"url":null,"provider_specific_fields":null}],"usage":{"input_tokens":2,"input_tokens_details":{"image_tokens":1,"text_tokens":1},"output_tokens":1,"total_tokens":3},"background":null,"output_format":null,"quality":null,"size":null}"#;
const BEDROCK_REPLY: &str = r#"{"images": ["c3RhYg=="]}"#;
const RECRAFT_REPLY: &str = r#"{"data":[{"url":"https://images.example/7.png"}]}"#;
const FAL_REPLY: &str = r#"{"images":[{"url":"https://fal.media/1.png","width":1024,"height":768,"content_type":"image/png"}]}"#;
// a submission whose polling URL is plain http on a host outside bfl.ai
const BFL_SUBMITTED: &str =
    r#"{"id":"task-1","polling_url":"http://127.0.0.1:9/v1/get_result?id=task-1"}"#;

async fn edited(
    calls: &ImageCalls,
    options: &ImageParams,
) -> Result<ImageEditResult, ImageRouteFailure> {
    let deployment = calls
        .executor
        .deployments
        .first()
        .expect("the deployment")
        .clone();
    let image = [ImageEditFile {
        content: b"abc".to_vec(),
        name: None,
    }];
    let files = ImageEditFiles {
        image: Some(&image),
        mask: None,
    };
    EditPort::edit(calls, deployment, Some("repaint the door"), files, options).await
}

fn one_image() -> ImageParams {
    ImageParams::from([(String::from("n"), Json::Number(Number::from(1_u8)))])
}

// a form text field as betterlite-http writes it: the disposition, a blank line, the value
fn field(name: &str, value: &str) -> String {
    format!("name=\"{name}\"\r\n\r\n{value}\r\n")
}

// The multipart edit uses the configured base and key, forwards quality, and returns image usage.
#[tokio::test]
async fn edit_route_openai_edit_sends_the_sdk_multipart_request() {
    let serving = answering(OPENAI_REPLY);
    let base = format!("http://{}/v1", serving.address);
    let config = loaded("openai/gpt-image-1", Some(&base), Some("sk-openai"));
    let (route, reader) = recorded(&config, &[]);
    let mut options = one_image();
    options.insert(String::from("quality"), Json::Text(String::from("hd")));
    let answer = edited(&route, &options).await.expect("the edit");
    assert!(reads(&reader).is_empty());
    assert_eq!(answer.body, body(OPENAI_ANSWER));
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/images/edits HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer sk-openai"), "{head}");
    assert!(head.contains("multipart/form-data"), "{head}");
    assert!(sent.body.contains(&field("model", "gpt-image-1")));
    assert!(sent.body.contains(&field("prompt", "repaint the door")));
    assert!(sent.body.contains(&field("n", "1")));
    assert!(sent.body.contains(&field("quality", "hd")), "{}", sent.body);
    assert!(
        sent.body
            .contains("name=\"image[]\"; filename=\"image.png\"")
    );
    assert!(!sent.body.contains("sk-openai"));
}

// an Azure edit posts OpenAI's form, without the model, to the deployment's dated images/edits URL with the api-key header
#[tokio::test]
async fn edit_route_azure_edit_posts_to_the_deployment_images_edits_url() {
    let serving = answering(OPENAI_REPLY);
    let config = parsed(&format!(
        "model_list:\n  - model_name: image-model\n    litellm_params:\n      model: azure/my-edits\n      api_base: \"http://{}\"\n      api_key: azure-key\n      api_version: \"2024-02-01\"\n",
        serving.address
    ));
    let (route, reader) = recorded(&config, &[]);
    let answer = edited(&route, &one_image()).await.expect("the edit");
    assert_eq!(answer.body, body(OPENAI_ANSWER));
    let sent = serving.finish().expect("the request");
    assert_eq!(
        sent.line,
        "POST /openai/deployments/my-edits/images/edits?api-version=2024-02-01 HTTP/1.1"
    );
    let head = sent.head.to_lowercase();
    assert!(head.contains("api-key: azure-key"), "{head}");
    assert!(head.contains("multipart/form-data"), "{head}");
    assert!(sent.body.contains(&field("prompt", "repaint the door")));
    assert!(!sent.body.contains("name=\"model\""), "{}", sent.body);
    assert!(reads(&reader).is_empty());
}

// async_image_edit_handler logs pre_call on a state of its own, and the attempt moves the prompt, the complete URL and the call time onto the request's object whether the call answers or fails
#[rstest]
#[case::answered("200 OK", OPENAI_REPLY, true)]
#[case::failed(
    "500 Internal Server Error",
    r#"{"error":{"message":"provider failed"}}"#,
    false
)]
#[tokio::test]
async fn edit_route_azure_edit_logs_its_pre_call_on_the_request_object(
    #[case] status: &str,
    #[case] answered_body: &str,
    #[case] answers: bool,
) {
    let headers = [("content-type", "application/json")];
    let reply = http_reply(status, &headers, answered_body);
    let serving = serve(reply, Duration::ZERO).expect("the fixture serves");
    let config = parsed(&format!(
        "model_list:\n  - model_name: image-model\n    litellm_params:\n      model: azure/my-edits\n      api_base: \"http://{}\"\n      api_key: azure-key\n      api_version: \"2024-02-01\"\n",
        serving.address
    ));
    let (route, _reader) = recorded(&config, &[]);
    let handle = logging(0.0);
    let mut client = RecordingClient::from(&route);
    client.logging = Some(handle.clone());
    let routed_id = Json::Text(String::from("data-call"));
    let info: Json = serde_json::from_str(r#"{"id":"routed-row"}"#).unwrap();
    client
        .logged_kwargs
        .insert(String::from("litellm_call_id"), routed_id.clone());
    client
        .logged_kwargs
        .insert(String::from("model_info"), info.clone());
    let attempt = Attempt {
        calls: &route,
        client,
    };
    let deployment = route.executor.deployments[0].clone();
    let image = [ImageEditFile {
        content: b"abc".to_vec(),
        name: None,
    }];
    let files = ImageEditFiles {
        image: Some(&image),
        mask: None,
    };
    let prompt = Some("repaint the door");
    let answer = EditPort::edit(&attempt, deployment, prompt, files, &one_image()).await;
    assert_eq!(answer.is_ok(), answers);
    let held = handle.state.lock().unwrap();
    let url = format!(
        "http://{}/openai/deployments/my-edits/images/edits?api-version=2024-02-01",
        serving.address
    );
    assert_eq!(held.litellm_params.get("api_base"), Some(&Json::Text(url)));
    let details = &held.model_call_details;
    let input = Json::Text(String::from("repaint the door"));
    assert_eq!(details.get("input"), Some(&input));
    let Some(Json::Text(started)) = details.get("api_call_start_time") else {
        panic!("pre_call stamped the provider call: {details:?}");
    };
    DateTime::parse_from_rfc3339(started).unwrap();
    // image_edit's update takes the router's litellm_call_id and model_info, and the object keeps its own id
    let Some(Json::Object(call_params)) = details.get("litellm_params") else {
        panic!("image_edit wrote the call's litellm_params: {details:?}");
    };
    assert_eq!(call_params.get("litellm_call_id"), Some(&routed_id));
    assert_eq!(held.litellm_params.get("model_info"), Some(&info));
    assert_eq!(held.litellm_call_id, "state-call");
}

// with no key or base of its own the Stability edit reads STABILITY_API_KEY, then STABILITY_API_BASE, and posts the form to the model's endpoint
#[tokio::test]
async fn edit_route_stability_edit_reads_its_key_and_base_and_posts_a_form() {
    let serving = answering(STABILITY_REPLY);
    let base = format!("http://{}", serving.address);
    let answers = [
        ("STABILITY_API_KEY", "sk-stab"),
        ("STABILITY_API_BASE", base.as_str()),
    ];
    let (route, reader) = recorded(&loaded("stability/inpaint", None, None), &answers);
    let answer = edited(&route, &ImageParams::new()).await.expect("the edit");
    assert_eq!(answer.reply.data[0].b64_json.as_deref(), Some("aGVsbG8="));
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v2beta/stable-image/edit/inpaint HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer sk-stab"), "{head}");
    assert!(head.contains("accept: application/json"), "{head}");
    assert!(head.contains("multipart/form-data"), "{head}");
    assert!(sent.body.contains(&field("prompt", "repaint the door")));
    assert!(sent.body.contains(&field("output_format", "png")));
    assert!(sent.body.contains("name=\"image\""), "{}", sent.body);
    assert_eq!(reads(&reader), ["STABILITY_API_KEY", "STABILITY_API_BASE"]);
}

// without STABILITY_API_KEY the config's ValueError answers before the base is read or anything is sent
#[tokio::test]
async fn edit_route_stability_edit_without_a_key_raises_before_the_base_read() {
    let (route, reader) = recorded(&loaded("stability/inpaint", None, None), &[]);
    let Err(failure) = edited(&route, &ImageParams::new()).await else {
        panic!("no key is set");
    };
    assert!(
        failure.message.contains("STABILITY_API_KEY"),
        "{}",
        failure.message
    );
    assert_eq!(reads(&reader), ["STABILITY_API_KEY"]);
}

// a Bedrock Stability edit invokes the model at the deployment's base with its bearer key and the first upload as base64
#[tokio::test]
async fn edit_route_bedrock_edit_reaches_the_invoke_path() {
    let serving = answering(BEDROCK_REPLY);
    let base = format!("http://{}", serving.address);
    let config = loaded(
        "bedrock/stability.stable-image-inpaint-v1:0",
        Some(&base),
        Some("bedrock-key"),
    );
    let (route, reader) = recorded(&config, &[]);
    let answer = edited(&route, &one_image()).await.expect("the edit");
    assert_eq!(answer.reply.data[0].b64_json.as_deref(), Some("c3RhYg=="));
    let sent = serving.finish().expect("the request");
    assert!(
        sent.line
            .starts_with("POST /model/stability.stable-image-inpaint-v1"),
        "{}",
        sent.line
    );
    assert!(sent.line.ends_with("/invoke HTTP/1.1"), "{}", sent.line);
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer bedrock-key"), "{head}");
    assert_eq!(
        body(&sent.body),
        body(r#"{"output_format": "png", "prompt": "repaint the door", "image": "YWJj"}"#)
    );
    assert!(reads(&reader).is_empty());
}

// Gemini bypasses the SDK provider source in production because Studio handles it first.
#[tokio::test]
async fn edit_route_gemini_edit_answers_the_missing_config_error() {
    let config = loaded(
        "gemini/gemini-2.5-flash-image",
        Some("http://127.0.0.1:9"),
        Some("sk-gemini"),
    );
    let (route, _reader) = recorded(&config, &[]);
    let deployment = route.executor.deployments.first().expect("the deployment");
    let image = [ImageEditFile {
        content: b"abc".to_vec(),
        name: None,
    }];
    let files = ImageEditFiles {
        image: Some(&image),
        mask: None,
    };
    let result = super::edit(
        (&route, &RecordingClient::from(&route)),
        deployment,
        Some("repaint the door"),
        files,
        &one_image(),
    )
    .await;
    let Err(failure) = result else {
        panic!("the SDK provider source does not serve Gemini edits");
    };
    assert!(
        failure
            .message
            .contains("image edit is not supported for gemini"),
        "{}",
        failure.message
    );
}

// with no key or base of its own the Recraft edit reads RECRAFT_API_KEY, then RECRAFT_API_BASE, and posts the first upload with the default strength to imageToImage
#[tokio::test]
async fn edit_route_recraft_edit_reads_its_key_and_base_and_posts_the_form() {
    let serving = answering(RECRAFT_REPLY);
    let base = format!("http://{}/", serving.address);
    let answers = [
        ("RECRAFT_API_KEY", "sk-recraft"),
        ("RECRAFT_API_BASE", base.as_str()),
    ];
    let (route, reader) = recorded(&loaded("recraft/recraftv3", None, None), &answers);
    let mut options = one_image();
    options.insert(
        String::from("style"),
        Json::Text(String::from("digital_illustration")),
    );
    let answer = edited(&route, &options).await.expect("the edit");
    assert_eq!(
        answer.reply.data[0].url.as_deref(),
        Some("https://images.example/7.png")
    );
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/images/imageToImage HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer sk-recraft"), "{head}");
    assert!(head.contains("multipart/form-data"), "{head}");
    assert!(sent.body.contains(&field("model", "recraftv3")));
    assert!(sent.body.contains(&field("strength", "0.2")));
    assert!(sent.body.contains(&field("prompt", "repaint the door")));
    assert!(sent.body.contains(&field("n", "1")));
    assert!(!sent.body.contains(r#"name="style""#), "{}", sent.body);
    assert!(
        sent.body.contains("name=\"image\"; filename=\"image.png\""),
        "{}",
        sent.body
    );
    assert!(!sent.body.contains("sk-recraft"));
    assert_eq!(reads(&reader), ["RECRAFT_API_KEY", "RECRAFT_API_BASE"]);
}

// without RECRAFT_API_KEY the config's ValueError answers before the base is read or anything is sent
#[tokio::test]
async fn edit_route_recraft_edit_without_a_key_raises_before_the_base_read() {
    let (route, reader) = recorded(&loaded("recraft/recraftv3", None, None), &[]);
    let Err(failure) = edited(&route, &one_image()).await else {
        panic!("no key is set");
    };
    assert!(
        failure.message.contains("RECRAFT_API_KEY is not set"),
        "{}",
        failure.message
    );
    assert_eq!(reads(&reader), ["RECRAFT_API_KEY"]);
}

// a named upload still goes out as image.png: the proxy hands the transform BytesIO, which has no name, and not a BufferedReader
#[tokio::test]
async fn edit_route_recraft_edit_sends_a_named_upload_as_image_png() {
    let serving = answering(RECRAFT_REPLY);
    let base = format!("http://{}", serving.address);
    let answers = [
        ("RECRAFT_API_KEY", "sk-recraft"),
        ("RECRAFT_API_BASE", base.as_str()),
    ];
    let (route, _reader) = recorded(&loaded("recraft/recraftv3", None, None), &answers);
    let image = [ImageEditFile {
        content: b"abc".to_vec(),
        name: Some(String::from("a.png")),
    }];
    let deployment = route
        .executor
        .deployments
        .first()
        .expect("the deployment")
        .clone();
    let files = ImageEditFiles {
        image: Some(&image),
        mask: None,
    };
    EditPort::edit(
        &route,
        deployment,
        Some("repaint the door"),
        files,
        &one_image(),
    )
    .await
    .expect("the edit");
    let sent = serving.finish().expect("the request");
    assert!(
        sent.body.contains("name=\"image\"; filename=\"image.png\""),
        "{}",
        sent.body
    );
    assert!(!sent.body.contains("a.png"), "{}", sent.body);
}

// a Fal reply that is JSON but not an object fails at response_json.get, outside get_error_class, so the reply's status is not the failure's
#[test]
fn fal_reply_that_is_not_an_object_raises_a_plain_exception() {
    let failure = FalCallError::Edit(FalEditError::Reply {
        source: FalImageError::ReplyNotAnObject {
            status: 200,
            headers: ImageHeaders::new(),
        },
    });
    assert!(matches!(
        ImageEditError::from(failure),
        ImageEditError::Raised(_)
    ));
}

// without a base of its own the edit reads HOSTED_VLLM_API_BASE, appends no second /v1, and sends the placeholder key the deployment resolved to
#[tokio::test]
async fn edit_route_hosted_vllm_edit_reads_its_base_from_the_secret() {
    let serving = answering(OPENAI_REPLY);
    let base = format!("http://{}/v1/", serving.address);
    let answers = [("HOSTED_VLLM_API_BASE", base.as_str())];
    let config = loaded("hosted_vllm/qwen-image-edit", None, None);
    let (route, reader) = recorded(&config, &answers);
    edited(&route, &one_image()).await.expect("the edit");
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/images/edits HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer fake-api-key"),
        "{head}"
    );
    assert_eq!(reads(&reader), ["HOSTED_VLLM_API_BASE"]);
}

// with no base anywhere the config's ValueError answers before anything is sent
#[tokio::test]
async fn edit_route_hosted_vllm_edit_without_a_base_raises() {
    let config = loaded("hosted_vllm/qwen-image-edit", None, Some("vllm-key"));
    let (route, reader) = recorded(&config, &[]);
    let Err(failure) = edited(&route, &one_image()).await else {
        panic!("no base is set");
    };
    assert!(
        failure
            .message
            .contains("api_base not set for Hosted VLLM images edits API"),
        "{}",
        failure.message
    );
    assert_eq!(reads(&reader), ["HOSTED_VLLM_API_BASE"]);
}

// quality is one of the names vLLM-Omni refuses, so the edit raises UnsupportedParamsError before any read or send
#[tokio::test]
async fn edit_route_hosted_vllm_edit_refuses_quality() {
    let config = loaded(
        "hosted_vllm/qwen-image-edit",
        Some("http://127.0.0.1:9"),
        Some("vllm-key"),
    );
    let (route, reader) = recorded(&config, &[]);
    let mut options = one_image();
    options.insert(String::from("quality"), Json::Text(String::from("high")));
    let Err(failure) = edited(&route, &options).await else {
        panic!("vLLM-Omni refuses quality");
    };
    assert!(
        failure
            .message
            .contains("not supported for model qwen-image-edit: quality"),
        "{}",
        failure.message
    );
    assert!(reads(&reader).is_empty());
}

// a Fal edit posts JSON with the upload inline as a data URL to the model's /edit endpoint under Key auth, and the answer keeps each image's provider fields
#[tokio::test]
async fn edit_route_fal_edit_posts_json_with_the_uploads_as_data_urls() {
    let serving = answering(FAL_REPLY);
    let base = format!("http://{}", serving.address);
    let model = "fal_ai/openai/gpt-image-2.5/flare";
    let config = loaded(model, Some(&base), Some("fal-key"));
    let (route, reader) = recorded(&config, &[]);
    let answer = edited(&route, &one_image()).await.expect("the edit");
    let image = &answer.reply.data[0];
    assert_eq!(image.url.as_deref(), Some("https://fal.media/1.png"));
    let fields = image
        .provider_specific_fields
        .as_ref()
        .expect("the provider fields");
    assert_eq!(fields["width"], Json::Number(Number::from(1024_u16)));
    assert_eq!(
        fields["content_type"],
        Json::Text(String::from("image/png"))
    );
    let Json::Object(answered) = &answer.body else {
        panic!("expected an image response object");
    };
    assert_eq!(
        answered["data"],
        body(
            r#"[{"b64_json":null,"provider_specific_fields":{"width":1024,"height":768,"content_type":"image/png"},"revised_prompt":null,"url":"https://fal.media/1.png"}]"#
        )
    );
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /openai/gpt-image-2.5/flare/edit HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: key fal-key"), "{head}");
    assert_eq!(
        body(&sent.body),
        body(
            r#"{"prompt":"repaint the door","image_urls":["data:image/png;base64,YWJj"],"num_images":1}"#
        )
    );
    assert!(reads(&reader).is_empty());
}

// the flux-lora-depth config reads FAL_AI_API_KEY, then FAL_AI_API_BASE, and posts its one control image to its fixed endpoint
#[tokio::test]
async fn edit_route_fal_depth_edit_reads_its_key_and_base_and_posts_one_image_url() {
    let serving = answering(FAL_REPLY);
    let base = format!("http://{}/", serving.address);
    let answers = [
        ("FAL_AI_API_KEY", "sk-fal"),
        ("FAL_AI_API_BASE", base.as_str()),
    ];
    let config = loaded("fal_ai/fal-ai/flux-lora-depth", None, None);
    let (route, reader) = recorded(&config, &answers);
    edited(&route, &one_image()).await.expect("the edit");
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /fal-ai/flux-lora-depth HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: key sk-fal"), "{head}");
    assert_eq!(
        body(&sent.body),
        body(
            r#"{"prompt":"repaint the door","image_url":"data:image/png;base64,YWJj","num_images":1}"#
        )
    );
    assert_eq!(reads(&reader), ["FAL_AI_API_KEY", "FAL_AI_API_BASE"]);
}

// without FAL_AI_API_KEY the config's ValueError answers before the base is read or anything is sent
#[tokio::test]
async fn edit_route_fal_edit_without_a_key_raises_before_the_base_read() {
    let config = loaded("fal_ai/openai/gpt-image-2.5/flare", None, None);
    let (route, reader) = recorded(&config, &[]);
    let Err(failure) = edited(&route, &one_image()).await else {
        panic!("no key is set");
    };
    assert!(
        failure.message.contains("FAL_AI_API_KEY is not set"),
        "{}",
        failure.message
    );
    assert_eq!(reads(&reader), ["FAL_AI_API_KEY"]);
}

// a BFL edit posts the first upload as base64 with the deployment's own key and base, and refuses a polling URL outside bfl.ai
#[tokio::test]
async fn edit_route_bfl_edit_submits_the_upload_and_refuses_an_untrusted_poll() {
    let serving = answering(BFL_SUBMITTED);
    let base = format!("http://{}", serving.address);
    let config = loaded(
        "black_forest_labs/flux-kontext-pro",
        Some(&base),
        Some("bfl-own"),
    );
    let (route, reader) = recorded(&config, &[]);
    let Err(failure) = edited(&route, &ImageParams::new()).await else {
        panic!("the polling URL is not trusted");
    };
    assert!(
        failure.message.contains("Rejected polling URL"),
        "{}",
        failure.message
    );
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/flux-kontext-pro HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("x-key: bfl-own"), "{head}");
    assert_eq!(
        body(&sent.body),
        body(r#"{"prompt":"repaint the door","input_image":"YWJj","output_format":"png"}"#)
    );
    assert!(reads(&reader).is_empty());
}

// without a key of its own the BFL edit reads BFL_API_KEY, then BLACK_FOREST_LABS_API_KEY, and raises before the base read or any send
#[tokio::test]
async fn edit_route_bfl_edit_without_a_key_raises_before_the_base_read() {
    let config = loaded("black_forest_labs/flux-kontext-pro", None, None);
    let (route, reader) = recorded(&config, &[]);
    let Err(failure) = edited(&route, &ImageParams::new()).await else {
        panic!("no key is set");
    };
    assert!(
        failure.message.contains("BFL_API_KEY is not set"),
        "{}",
        failure.message
    );
    assert_eq!(reads(&reader), ["BFL_API_KEY", "BLACK_FOREST_LABS_API_KEY"]);
}

mod media_providers;
