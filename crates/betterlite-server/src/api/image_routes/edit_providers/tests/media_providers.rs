#![cfg(test)]

use std::error::Error as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_core::api::image_edit_call::send::ImageEditProvider as _;
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_http::proxy::pool::PoolError;
use betterlite_http_fixture::reply::reply as http_reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_openai::image_edits::file::ImageEditFile;
use betterlite_openai::openrouter_chat::error::OpenRouterError;
use betterlite_openai::openrouter_image::shared::{ImageConfigError, ImageHiddenParams};
use betterlite_provider::api::image_contracts::edit::BaseImageEditConfig as _;
use betterlite_provider::api::image_contracts::error::ImageContractError;
use betterlite_provider::api::image_contracts::shared::base_exception;
use betterlite_provider::api::image_edit_http::error::{ImageEditHttpError, RequestError};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;

use super::super::openrouter::{EditFailure, OpenRouterEdit, OpenRouterEdits};
use super::super::{ImageMetadata, edit};
use super::{
    ImageCalls, ImageEditError, ImageEditFiles, ImageEditResult, ImageHeaders, ImageParams, Json,
    OPENAI_ANSWER, OPENAI_REPLY, RecordingClient, answering, body, edited, field, loaded,
    one_image, parsed, reads, recorded,
};

const OPENROUTER_MODEL: &str = "openrouter/google/gemini-2.5-flash-image";

// no handler asks these for their params or form choice, since the options were mapped before the send; both still answer LiteLLM's list, JSON, and what they are given
#[tokio::test]
async fn openrouter_edit_configs_answer_their_params() {
    let (route, _reader) = recorded(&loaded(OPENROUTER_MODEL, None, None), &[]);
    let provider = OpenRouterEdits {
        calls: &route,
        client: &RecordingClient::from(&route),
        outcome: Mutex::new(Ok(ImageMetadata::default())),
    };
    let model = "google/gemini-2.5-flash-image";
    assert_eq!(
        provider.supported_openai_params(model),
        ["size", "quality", "n"]
    );
    assert!(!provider.use_multipart_form_data());
    let config = OpenRouterEdit {
        body: ImageParams::new(),
        auth: ImageHeaders::new(),
        url: String::new(),
        clock: route.executor.clock,
        hidden: Mutex::new(ImageHiddenParams::default()),
    };
    assert_eq!(
        config.get_supported_openai_params(model),
        ["size", "quality", "n"]
    );
    let mapped =
        ImageParams::from([(String::from("image_config"), body(r#"{"image_size":"4K"}"#))]);
    assert_eq!(config.map_openai_params(&mapped, model, false), mapped);
    assert!(!config.use_multipart_form_data());
}

#[tokio::test]
async fn edit_keeps_contract_source() {
    let (route, _reader) = recorded(&loaded(OPENROUTER_MODEL, None, None), &[]);
    let provider = OpenRouterEdits {
        calls: &route,
        client: &RecordingClient::from(&route),
        outcome: Mutex::new(Ok(ImageMetadata::default())),
    };
    let cause = ImageContractError::ApiBaseRequired;
    let error = ImageEditHttpError::Config(EditFailure::from(cause));
    assert!(matches!(
        provider.handler_failure(error),
        ImageEditError::Raised(_)
    ));
    {
        let outcome = provider.outcome.lock().unwrap();
        let failure = outcome.as_ref().unwrap_err();
        let source = failure.source().unwrap();
        assert_eq!(source.downcast_ref::<ImageContractError>(), Some(&cause));
    }
    let failure = provider.metadata(None).unwrap_err();
    assert_eq!(failure.status, 500);
    assert_eq!(failure.message, "api_base is required");
}

#[tokio::test]
async fn edit_keeps_reply_status() {
    let (route, _reader) = recorded(&loaded(OPENROUTER_MODEL, None, None), &[]);
    let provider = OpenRouterEdits {
        calls: &route,
        client: &RecordingClient::from(&route),
        outcome: Mutex::new(Ok(ImageMetadata::default())),
    };
    let reply = OpenRouterError {
        message: String::from("invalid reply"),
        status_code: 422,
        headers: ImageHeaders::new(),
    };
    let error = ImageEditHttpError::Config(EditFailure::Reply(reply.clone()));
    let ImageEditError::Provider(mapped) = provider.handler_failure(error) else {
        panic!("the provider supplied a status");
    };
    assert_eq!(mapped.status_code, 422);
    assert_eq!(mapped.message, reply.message);
    assert!(!mapped.status_code_is_synthesized);
    assert!(matches!(
        provider.outcome.lock().unwrap().as_ref(),
        Err(EditFailure::Reply(original)) if original == &reply
    ));
}

#[tokio::test]
async fn edit_handler_error_sources() {
    let (route, _reader) = recorded(&loaded(OPENROUTER_MODEL, None, None), &[]);
    let provider = OpenRouterEdits {
        calls: &route,
        client: &RecordingClient::from(&route),
        outcome: Mutex::new(Ok(ImageMetadata::default())),
    };
    let mut transport = base_exception("client closed", 500, &ImageHeaders::new());
    transport.status_code_is_synthesized = true;
    let failure = ImageEditHttpError::Provider(Box::new(transport));
    let ImageEditError::Provider(mapped) = provider.handler_failure(failure) else {
        panic!("the handler supplied a transport status");
    };
    assert_eq!(mapped.status_code, 500);
    assert_eq!(mapped.message, "client closed");
    assert!(mapped.status_code_is_synthesized);
    let log = ImageEditHttpError::Logging(PrePostError::RawRequestCaptured);
    assert!(matches!(
        provider.handler_failure(log),
        ImageEditError::Logging(PrePostError::RawRequestCaptured)
    ));
    let request = ImageEditHttpError::Request(RequestError::FieldType {
        field: String::from("model"),
    });
    let _mapped_request = provider.handler_failure(request);
    assert!(matches!(
        provider.outcome.lock().unwrap().as_ref(),
        Err(EditFailure::Request(RequestError::FieldType { field })) if field == "model"
    ));
    let client = ImageEditHttpError::Client(ClientError::Pool(PoolError::Closed));
    let _mapped_client = provider.handler_failure(client);
    assert!(matches!(
        provider.outcome.lock().unwrap().as_ref(),
        Err(EditFailure::Client(ClientError::Pool(PoolError::Closed)))
    ));
}

#[tokio::test]
async fn openrouter_keeps_typed_causes() {
    let (route, _reader) = recorded(&loaded(OPENROUTER_MODEL, None, None), &[]);
    let provider = OpenRouterEdits {
        calls: &route,
        client: &RecordingClient::from(&route),
        outcome: Mutex::new(Ok(ImageMetadata::default())),
    };
    let source = SecretLookupError::EnvironmentVariableMissing {
        name: String::from("OPENROUTER_API_KEY"),
    };
    let _mapped = provider.handler_failure(ImageEditHttpError::Config(EditFailure::Secret(source)));
    assert!(matches!(
        provider.outcome.lock().unwrap().as_ref(),
        Err(EditFailure::Secret(SecretLookupError::EnvironmentVariableMissing { name })) if name == "OPENROUTER_API_KEY"
    ));

    let failure = provider.metadata(None).unwrap_err();
    assert_eq!(failure.status, 500);
    assert_eq!(
        failure.message,
        "the OpenRouter credentials could not be resolved"
    );

    let missing = OpenRouterEdits {
        calls: &route,
        client: &RecordingClient::from(&route),
        outcome: Mutex::new(Ok(ImageMetadata::default())),
    };
    let cause = EditFailure::Config(ImageConfigError::MissingApiKey);
    let _error = missing.handler_failure(ImageEditHttpError::Config(cause));
    assert!(matches!(
        missing.outcome.lock().unwrap().as_ref(),
        Err(EditFailure::Config(ImageConfigError::MissingApiKey))
    ));
}

// a reply that does not fit OpenRouter's shape answers OpenRouterException with the transform's message
#[tokio::test]
async fn edit_route_openrouter_edit_reply_error_keeps_the_transform_message() {
    let serving = answering(r#"{"choices":"none"}"#);
    let base = format!("http://{}/api/v1", serving.address);
    let config = loaded(OPENROUTER_MODEL, Some(&base), Some("sk-OpenRouter"));
    let (route, _reader) = recorded(&config, &[]);
    let Err(failure) = edited(&route, &one_image()).await else {
        panic!("the reply does not fit");
    };
    assert!(
        failure
            .message
            .contains("Error transforming OpenRouter image edit response: choices: invalid type: a string, expected a list"),
        "{}",
        failure.message
    );
    serving.finish().expect("the request");
}
// an edit reply whose prompt counts the input image's tokens, with the cost and its details OpenRouter reports
const OPENROUTER_REPLY: &str = r#"{"model":"google/gemini-2.5-flash-image","choices":[{"message":{"role":"assistant","images":[{"type":"image_url","image_url":{"url":"data:image/png;base64,QUJD"}}]}}],"usage":{"prompt_tokens":20,"total_tokens":1310,"completion_tokens_details":{"image_tokens":1290},"prompt_tokens_details":{"image_tokens":8},"cost":2,"cost_details":{"upstream_inference_cost":1.5}}}"#;

fn assert_bearer(head: &str, key: &str) {
    let mut credentials = head.lines().filter_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization")
            .then(|| value.trim())
    });
    assert_eq!(credentials.next().unwrap(), format!("Bearer {key}"));
    assert_eq!(credentials.next(), None);
}

async fn edit_with_metadata(
    route: &ImageCalls,
    options: &ImageParams,
) -> (ImageEditResult, ImageMetadata) {
    let deployment = route.executor.deployments.first().unwrap();
    let images = [ImageEditFile {
        name: None,
        content: b"abc".to_vec(),
    }];
    let files = ImageEditFiles {
        image: Some(&images),
        mask: None,
    };
    let port = (route, &RecordingClient::from(route));
    edit(port, deployment, Some("repaint the door"), files, options)
        .await
        .unwrap()
}

// OpenRouterImageEditConfig sends one JSON chat body, the upload as a data URL before the prompt, and its reply splits the prompt tokens around the input image
#[tokio::test]
async fn edit_route_openrouter_edit_posts_one_chat_body() {
    let headers = [
        ("content-type", "application/json"),
        ("x-ratelimit-remaining-requests", "9"),
        ("x-litellm-response-cost", "5"),
    ];
    let serving = serve(
        http_reply("200 OK", &headers, OPENROUTER_REPLY),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let base = format!("http://{}/api/v1/", serving.address);
    let config = loaded(OPENROUTER_MODEL, Some(&base), Some("sk-OpenRouter"));
    let (mut route, reader) = recorded(&config, &[("OPENROUTER_API_KEY", "sk-Env")]);
    Arc::get_mut(&mut route.executor).expect("one owner").clock = || 1_700_000_000_u64;
    let mut options = one_image();
    options.insert(String::from("size"), Json::Text(String::from("1792x1024")));
    options.insert(String::from("quality"), Json::Text(String::from("high")));
    let (answer, metadata) = edit_with_metadata(&route, &options).await;
    assert_eq!(
        metadata.optional_params["image_config"],
        body(r#"{"aspect_ratio":"16:9","image_size":"4K"}"#)
    );
    let hidden = metadata.hidden;
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /api/v1/chat/completions HTTP/1.1");
    assert_bearer(&sent.head, "sk-OpenRouter");
    assert!(!sent.head.to_lowercase().contains("multipart/form-data"));
    assert_eq!(
        body(&sent.body),
        body(
            r#"{"model":"google/gemini-2.5-flash-image","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,YWJj"}},{"type":"text","text":"repaint the door"}]}],"modalities":["image","text"],"n":1,"image_config":{"aspect_ratio":"16:9","image_size":"4K"}}"#
        )
    );
    assert!(reads(&reader).is_empty());
    assert_openrouter_reply(&answer, hidden);
}

fn assert_openrouter_reply(answer: &ImageEditResult, hidden: ImageHiddenParams) {
    assert_eq!(answer.reply.created, 1_700_000_000);
    assert_eq!(answer.reply.data[0].b64_json.as_deref(), Some("QUJD"));
    let usage = &answer.reply.usage;
    assert_eq!(usage.input_tokens, 20);
    assert_eq!(usage.input_tokens_details.image_tokens, 8);
    assert_eq!(usage.input_tokens_details.text_tokens, 12);
    assert_eq!(usage.output_tokens, 1290);
    assert_eq!(usage.total_tokens, 1310);
    let Json::Object(answered) = &answer.body else {
        panic!("the edit answers an object");
    };
    assert!(!answered.contains_key("_hidden_params"));
    assert_eq!(
        hidden.model,
        Some(body(r#""google/gemini-2.5-flash-image""#))
    );
    assert_eq!(
        hidden.response_cost_details.map(Json::Object),
        Some(body(r#"{"upstream_inference_cost":1.5}"#))
    );
    let provider = hidden.additional_headers;
    // the reply's own cost header loses to the cost the transform reported
    assert_eq!(
        provider["llm_provider-x-litellm-response-cost"],
        body("2.0")
    );
    assert_eq!(provider["x-ratelimit-remaining-requests"], body(r#""9""#));
    assert_eq!(
        provider["llm_provider-x-ratelimit-remaining-requests"],
        body(r#""9""#)
    );
}

// without a key of the deployment's own the edit reads OPENROUTER_API_KEY, then OPENROUTER_API_BASE, and a reply without usage reports no cost
#[tokio::test]
async fn edit_route_openrouter_edit_reads_its_key_and_base() {
    let serving = answering(r#"{"choices":[]}"#);
    let base = format!("http://{}/api/v1", serving.address);
    let answers = [
        ("OPENROUTER_API_KEY", "sk-Env"),
        ("OPENROUTER_API_BASE", base.as_str()),
    ];
    let (route, reader) = recorded(&loaded(OPENROUTER_MODEL, None, None), &answers);
    let (answer, metadata) = edit_with_metadata(&route, &one_image()).await;
    let hidden = metadata.hidden;
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /api/v1/chat/completions HTTP/1.1");
    assert_bearer(&sent.head, "sk-Env");
    assert_eq!(
        reads(&reader),
        ["OPENROUTER_API_KEY", "OPENROUTER_API_BASE"]
    );
    assert!(answer.reply.data.is_empty());
    assert_eq!(answer.reply.usage.input_tokens, 0);
    let Json::Object(answered) = &answer.body else {
        panic!("the edit answers an object");
    };
    assert!(!answered.contains_key("_hidden_params"));
    assert_eq!(
        hidden.model,
        Some(body(r#""google/gemini-2.5-flash-image""#))
    );
    assert!(hidden.response_cost_details.is_none());
    assert!(
        !hidden
            .additional_headers
            .contains_key("llm_provider-x-litellm-response-cost")
    );
}

// a clock past what a timestamp holds fails the edit instead of stamping a wrapped time
#[tokio::test]
async fn edit_route_openrouter_edit_rejects_a_clock_past_the_timestamp_range() {
    let serving = answering(OPENROUTER_REPLY);
    let base = format!("http://{}/api/v1", serving.address);
    let config = loaded(OPENROUTER_MODEL, Some(&base), Some("sk-OpenRouter"));
    let (mut route, _reader) = recorded(&config, &[]);
    Arc::get_mut(&mut route.executor).expect("one owner").clock = || u64::MAX;
    let Err(failure) = edited(&route, &one_image()).await else {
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

// litellm.api_key stands in for the deployment's key, so OPENROUTER_API_KEY is never read and the base still is
#[tokio::test]
async fn edit_route_openrouter_edit_takes_the_global_key() {
    let serving = answering(OPENROUTER_REPLY);
    let base = format!("http://{}/api/v1", serving.address);
    let config = parsed(&format!(
        "model_list:\n  - model_name: image-model\n    litellm_params:\n      model: {OPENROUTER_MODEL}\nlitellm_settings:\n  api_key: sk-Global\n"
    ));
    let answers = [
        ("OPENROUTER_API_KEY", "sk-Env"),
        ("OPENROUTER_API_BASE", base.as_str()),
    ];
    let (route, reader) = recorded(&config, &answers);
    edited(&route, &one_image()).await.expect("the edit");
    let sent = serving.finish().expect("the request");
    assert_bearer(&sent.head, "sk-Global");
    assert_eq!(reads(&reader), ["OPENROUTER_API_BASE"]);
}

// with no key anywhere the config's ValueError answers before the base is read or anything is sent
#[tokio::test]
async fn edit_route_openrouter_edit_without_a_key_raises_before_the_base_read() {
    let (route, reader) = recorded(&loaded(OPENROUTER_MODEL, None, None), &[]);
    let Err(failure) = edited(&route, &one_image()).await else {
        panic!("no key is set");
    };
    assert!(
        failure.message.contains("OPENROUTER_API_KEY is not set"),
        "{}",
        failure.message
    );
    assert_eq!(reads(&reader), ["OPENROUTER_API_KEY"]);
}
// a hosted vLLM edit posts OpenAI's form under the base's /v1 with the deployment's key, and reads no secret
#[tokio::test]
async fn edit_route_hosted_vllm_edit_posts_the_openai_form_under_v1() {
    let serving = answering(OPENAI_REPLY);
    let base = format!("http://{}", serving.address);
    let config = loaded("hosted_vllm/qwen-image-edit", Some(&base), Some("vllm-key"));
    let (route, reader) = recorded(&config, &[]);
    let answer = edited(&route, &one_image()).await.expect("the edit");
    assert_eq!(answer.body, body(OPENAI_ANSWER));
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/images/edits HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer vllm-key"), "{head}");
    assert!(head.contains("multipart/form-data"), "{head}");
    assert!(sent.body.contains(&field("model", "qwen-image-edit")));
    assert!(sent.body.contains(&field("prompt", "repaint the door")));
    assert!(sent.body.contains(&field("n", "1")));
    assert!(
        sent.body
            .contains("name=\"image[]\"; filename=\"image.png\"")
    );
    assert!(reads(&reader).is_empty());
}
