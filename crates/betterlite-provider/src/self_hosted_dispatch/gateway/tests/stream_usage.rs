use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_prompts::arguments::json::Json;
use rstest::rstest;

use crate::operation::{ChatOperation, OperationRequest};
use crate::provider::Provider;
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::gateway::TEXT_COMPLETION_ROUTE;

use super::{NO_SETTINGS, body_of, catalog, deployment, server_runtime};

const OPENAI_BASE: &str = "https://api.openai.com/v1";

const STREAMED: &[u8] =
    br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true}"#;

// a streamed chat operation over a request the test writes
fn streamed_chat(source: &[u8]) -> OperationRequest {
    let request = ChatRequest::parse(source).expect("the chat request");
    OperationRequest::Stream(Box::new(ChatOperation {
        model: String::from("up-model"),
        request,
        control: ControlOptions::default(),
    }))
}

// the text route's streaming marker, named before the provider call the streaming path sends
fn mark_text_route(request: &mut OperationRequest) {
    let OperationRequest::Stream(operation) = request else {
        panic!("only a stream reaches the text route");
    };
    operation.request.passthrough.insert(
        String::from(TEXT_COMPLETION_ROUTE),
        serde_json::Value::Bool(true),
    );
}

// the include_usage the member's body carries for one stream over the given base
fn sent_usage(member: SelfHosted, api_base: &str, request: &OperationRequest) -> Option<Json> {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment(api_base, Some("sk-own"), Some(&runtime));
    let prepared = Provider::SelfHosted(member)
        .prepare(request, &built, &catalog())
        .expect("the prepared stream");
    let body = body_of(&prepared);
    let Some(Json::Object(options)) = body.get("stream_options") else {
        assert!(body.get("stream_options").is_none(), "{body:?}");
        return None;
    };
    options.get("include_usage").cloned()
}

// get_stream_options asks only an OpenAI-backed base for usage, and LM Studio's own server is not one
#[test]
fn lm_studio_stream_on_its_own_base_gets_none() {
    let usage = sent_usage(
        SelfHosted::LmStudio,
        "http://host:1234/v1",
        &streamed_chat(STREAMED),
    );
    assert_eq!(usage, None);
}

// LM Studio reaches _complete_custom_openai, and text_completion calls completion, so both routes get the SDK default
#[rstest]
#[case::chat_route(false)]
#[case::text_route(true)]
fn lm_studio_stream_on_an_openai_base_gets_include_usage(#[case] text_route: bool) {
    let mut request = streamed_chat(STREAMED);
    if text_route {
        mark_text_route(&mut request);
    }
    let usage = sent_usage(SelfHosted::LmStudio, OPENAI_BASE, &request);
    assert_eq!(usage, Some(Json::Bool(true)));
}

// _complete_hosted_vllm posts through base_llm_http_handler, which adds no stream_options of its own
#[test]
fn hosted_vllm_stream_on_an_openai_base_gets_none() {
    let usage = sent_usage(
        SelfHosted::HostedVllm,
        OPENAI_BASE,
        &streamed_chat(STREAMED),
    );
    assert_eq!(usage, None);
}

// a caller's own stream_options go out as given, on the base handler and the SDK handler alike
#[rstest]
#[case::hosted_vllm(SelfHosted::HostedVllm, false)]
#[case::lm_studio(SelfHosted::LmStudio, false)]
#[case::lm_studio_text_route(SelfHosted::LmStudio, true)]
fn member_streams_send_the_callers_options_as_given(
    #[case] member: SelfHosted,
    #[case] text_route: bool,
) {
    let mut request = streamed_chat(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":false}}"#,
    );
    if text_route {
        mark_text_route(&mut request);
    }
    let usage = sent_usage(member, OPENAI_BASE, &request);
    assert_eq!(usage, Some(Json::Bool(false)));
}
