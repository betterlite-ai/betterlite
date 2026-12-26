#![cfg(test)]

use std::collections::BTreeSet;

use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use http::HeaderMap;
use rstest::rstest;
use secrecy::SecretString;

use super::MediaProviders;
use crate::operation::{
    ChatCompletion, ChatOperation, OperationError, OperationRequest, OperationResult,
};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter as _;

const MODEL: &str = "fal-ai/moondream3-preview/query";
const VISION: &str = r#"{"model":"fal-vision","messages":[{"role":"user","content":[{"type":"text","text":"What is in the picture?"},{"type":"image_url","image_url":{"url":"https://images.test/cat.png"}}]}],"temperature":0.5,"reasoning_effort":"low","extra_headers":{"x-trace":"trace-1"}}"#;

fn fal_deployment(api_base: &str, api_key: Option<&str>) -> Deployment {
    let params = serde_json::from_str(&format!(r#"{{"model":"{MODEL}"}}"#)).unwrap();
    let mut deployment = Deployment::from_params(params).unwrap();
    api_base.clone_into(&mut deployment.api_base);
    deployment.api_key = api_key.map(|key| SecretString::from(key.to_owned()));
    deployment
}

fn operation_request(body: &str, streamed: bool) -> OperationRequest {
    let chat = Box::new(ChatOperation {
        model: String::from("fal-vision"),
        request: ChatRequest::parse(body.as_bytes()).unwrap(),
        control: ControlOptions::default(),
    });
    if streamed {
        OperationRequest::Stream(chat)
    } else {
        OperationRequest::Chat(chat)
    }
}

fn fal_prepare(
    member: MediaProviders,
    body: &str,
    deployment: &Deployment,
    streamed: bool,
) -> Result<PreparedRequest, OperationError> {
    let request = operation_request(body, streamed);
    let catalog = CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    };
    member.prepare(&request, deployment, &catalog)
}

fn refusal(result: Result<PreparedRequest, OperationError>) -> (u16, String) {
    let Err(OperationError::Provider { response }) = result else {
        panic!("the call was expected to answer a provider error");
    };
    (response.status, String::from_utf8(response.body).unwrap())
}

fn reply(status: u16, body: &str) -> Upstream {
    Upstream::Buffered(UpstreamResponse {
        status,
        headers: HeaderMap::new(),
        body: body.as_bytes().to_vec(),
    })
}

#[rstest]
#[case::fal_ai("fal_ai", Some(MediaProviders::FalAi))]
#[case::black_forest_labs("black_forest_labs", Some(MediaProviders::BlackForestLabs))]
#[case::recraft("recraft", Some(MediaProviders::Recraft))]
#[case::topaz("topaz", Some(MediaProviders::Topaz))]
#[case::runwayml("runwayml", Some(MediaProviders::Runwayml))]
#[case::unrecognized("fal", None)]
fn media_providers_answer_their_family_slugs(
    #[case] slug: &str,
    #[case] expected: Option<MediaProviders>,
) {
    assert_eq!(MediaProviders::from_slug(slug), expected);
    if let Some(member) = expected {
        assert_eq!(member.slug(), slug);
    }
}

#[test]
fn fal_chat_refuses_a_stream_before_it_reads_a_key() {
    let deployment = fal_deployment("", None);
    let streamed = VISION.replace(r#""temperature""#, r#""stream":true,"temperature""#);
    let answer = refusal(fal_prepare(
        MediaProviders::FalAi,
        &streamed,
        &deployment,
        true,
    ));
    assert_eq!(
        answer,
        (
            400,
            String::from("fal_ai chat completions do not support streaming")
        )
    );
}

#[test]
fn fal_chat_posts_the_prompt_and_image_under_the_fal_key() {
    let deployment = fal_deployment("https://fal.test/", Some("fal-key"));
    let prepared = fal_prepare(MediaProviders::FalAi, VISION, &deployment, false).unwrap();
    let PreparedRequest::Chat(chat) = prepared else {
        panic!("a Fal chat call prepares one chat request");
    };
    assert_eq!(
        chat.http.url.as_str(),
        "https://fal.test/fal-ai/moondream3-preview/query"
    );
    let authorization = chat.http.headers.get("authorization").unwrap();
    assert_eq!(authorization, "Key fal-key");
    assert!(authorization.is_sensitive());
    assert_eq!(
        chat.http.headers.get("content-type").unwrap(),
        "application/json"
    );
    assert_eq!(chat.http.headers.get("x-trace").unwrap(), "trace-1");
    assert_eq!(
        String::from_utf8(chat.http.body).unwrap(),
        r#"{"prompt":"What is in the picture?","image_url":"https://images.test/cat.png","reasoning":true,"temperature":0.5}"#
    );
}

#[test]
fn fal_chat_without_a_base_posts_to_fal_run() {
    let deployment = fal_deployment("", Some("fal-key"));
    let prepared = fal_prepare(MediaProviders::FalAi, VISION, &deployment, false).unwrap();
    let PreparedRequest::Chat(chat) = prepared else {
        panic!("a Fal chat call prepares one chat request");
    };
    assert_eq!(
        chat.http.url.as_str(),
        "https://fal.run/fal-ai/moondream3-preview/query"
    );
}

#[rstest]
#[case::no_key(VISION, None, 500, "FAL_AI_API_KEY is not set")]
#[case::text_only(
    r#"{"messages":[{"role":"user","content":"hello"}]}"#,
    Some("fal-key"),
    400,
    "fal_ai chat completions require exactly one image_url content part in the user message"
)]
fn fal_chat_refusals_keep_the_source_status(
    #[case] body: &str,
    #[case] api_key: Option<&str>,
    #[case] status: u16,
    #[case] message: &str,
) {
    let deployment = fal_deployment("https://fal.test", api_key);
    let answer = refusal(fal_prepare(MediaProviders::FalAi, body, &deployment, false));
    assert_eq!(answer, (status, String::from(message)));
}

#[test]
fn media_slugs_without_a_chat_arm_name_their_slug() {
    let deployment = fal_deployment("https://recraft.test", Some("recraft-key"));
    let result = fal_prepare(MediaProviders::Recraft, VISION, &deployment, false);
    let Err(OperationError::UnavailableAdapter { provider }) = result else {
        panic!("recraft has no chat arm");
    };
    assert_eq!(provider, "recraft");
}

#[test]
fn fal_chat_reply_fills_the_first_choice() {
    let deployment = fal_deployment("https://fal.test", Some("fal-key"));
    let prepared = fal_prepare(MediaProviders::FalAi, VISION, &deployment, false).unwrap();
    let body = r#"{"output":"A cat.","reasoning":"whiskers","finish_reason":"length","usage_info":{"input_tokens":5,"output_tokens":3}}"#;
    let decoded = MediaProviders::FalAi.decode(&prepared, reply(200, body));
    let Ok(OperationResult::Chat(ChatCompletion::OpenAi(answer))) = decoded else {
        panic!("a Fal reply decodes into a chat completion");
    };
    assert_eq!(answer.model, MODEL);
    let choice = answer.choices.first().unwrap();
    assert_eq!(choice.message.content.as_deref(), Some("A cat."));
    assert_eq!(
        choice.message.reasoning_content.as_deref(),
        Some("whiskers")
    );
    assert_eq!(choice.finish_reason.as_deref(), Some("length"));
    assert_eq!(
        (
            answer.usage.prompt_tokens,
            answer.usage.completion_tokens,
            answer.usage.total_tokens
        ),
        (5, 3, 8)
    );
}

#[test]
fn fal_chat_keeps_a_refused_reply_as_the_provider_sent_it() {
    let deployment = fal_deployment("https://fal.test", Some("fal-key"));
    let prepared = fal_prepare(MediaProviders::FalAi, VISION, &deployment, false).unwrap();
    let decoded = MediaProviders::FalAi.decode(&prepared, reply(401, r#"{"detail":"bad key"}"#));
    let Err(OperationError::Provider { response }) = decoded else {
        panic!("a refused reply stays the provider's answer");
    };
    assert_eq!(response.status, 401);
    assert_eq!(response.body, br#"{"detail":"bad key"}"#);
}
