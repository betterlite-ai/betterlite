use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_prompts::arguments::json::Json;
use rstest::rstest;

use crate::operation::{ChatOperation, OperationError, OperationRequest};
use crate::provider::Provider;
use crate::self_hosted_dispatch::SelfHosted;

use super::{
    NO_SETTINGS, body_of, catalog, chat, deployment, embedding, http_of, provider_error,
    server_runtime,
};

// a chat operation whose user message carries a text-only content list
fn chat_with_parts() -> OperationRequest {
    let request = ChatRequest::parse(
        br#"{"model":"g","messages":[{"role":"user","content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]}]}"#,
    )
    .expect("the chat request");
    OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("up-model"),
        request,
        control: ControlOptions::default(),
    }))
}

// the content of the request's first message, over a base every member here accepts
fn content_of(request: &OperationRequest, member: SelfHosted) -> Json {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment(
        "http://host:22088/engines/llama.cpp",
        Some("dummy-key"),
        Some(&runtime),
    );
    let prepared = Provider::SelfHosted(member)
        .prepare(request, &built, &catalog())
        .expect("the prepared chat");
    let body = body_of(&prepared);
    let Some(Json::List(messages)) = body.get("messages") else {
        panic!("the body lists its messages: {body:?}");
    };
    let Json::Object(message) = &messages[0] else {
        panic!("the message is an object: {messages:?}");
    };
    let Some(content) = message.get("content") else {
        panic!("the message carries content: {body:?}");
    };
    content.clone()
}

// docker_model_runner's transform joins a text-only content list into one string before the base transform runs
#[test]
fn docker_model_runner_joins_text_parts() {
    let content = content_of(&chat_with_parts(), SelfHosted::DockerModelRunner);
    assert_eq!(content, Json::Text(String::from("ab")));
}

// a member with no transform of its own keeps the caller's content list as sent
#[test]
fn other_members_keep_their_text_parts() {
    let content = content_of(&chat_with_parts(), SelfHosted::Llamafile);
    let Json::List(parts) = content else {
        panic!("llamafile keeps the parts list");
    };
    assert_eq!(parts.len(), 2);
}

// a member outside the three that need a base takes get_complete_url's default endpoint
#[test]
fn a_member_without_a_base_takes_the_default_endpoint() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("", Some("sk-file"), Some(&runtime));
    let prepared = Provider::SelfHosted(SelfHosted::Llamafile)
        .prepare(&chat(None, false), &built, &catalog())
        .expect("the prepared chat");
    assert_eq!(
        http_of(&prepared).url.as_str(),
        "https://api.openai.com/chat/completions"
    );
}

// lm_studio and xinference need their own base, so an empty one answers the 400 their arm raises
#[rstest]
#[case::lm_studio(SelfHosted::LmStudio)]
#[case::xinference(SelfHosted::Xinference)]
fn a_member_without_a_base_is_refused(#[case] member: SelfHosted) {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("", None, Some(&runtime));
    let error = Provider::SelfHosted(member)
        .prepare(&chat(None, false), &built, &catalog())
        .expect_err("no base builds no request");
    let (status, message) = provider_error(&error);
    let slug = member.slug();
    assert_eq!(status, 400);
    assert_eq!(
        message,
        format!("api_base is required for {slug}. Please pass `api_base`")
    );
}

// lemonade, docker_model_runner and vllm have no embedding() arm at the pin, so prepare answers UnsupportedOperation
#[rstest]
#[case::lemonade(SelfHosted::Lemonade)]
#[case::docker_model_runner(SelfHosted::DockerModelRunner)]
#[case::vllm(SelfHosted::Vllm)]
fn members_without_an_embedding_arm_are_refused(#[case] member: SelfHosted) {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:8000/v1", Some("sk-e"), Some(&runtime));
    let error = Provider::SelfHosted(member)
        .prepare(&embedding(), &built, &catalog())
        .expect_err("the member has no embedding arm");
    let OperationError::UnsupportedOperation {
        provider,
        operation,
    } = error
    else {
        panic!("{member:?} refuses embeddings with UnsupportedOperation");
    };
    assert_eq!(provider, member.slug());
    assert_eq!(operation, "embedding");
}
