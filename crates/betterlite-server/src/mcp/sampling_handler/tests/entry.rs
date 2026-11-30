use std::collections::BTreeMap;

use betterlite_core::api::request_destination::RequestData;
use betterlite_mcp::sampling_convert::content::McpContentBlock;
use betterlite_mcp::sampling_convert::response::{SamplingErrorData, SamplingResponse, StopReason};
use betterlite_openai::chat::response::{
    AssistantMessage, ChatChoice, ChatResponse, ChatUsage, MessageProviderFields,
};

use super::super::entry::handle_create_message;
use super::fakes::{
    Harness, Pipeline, keyed, model_context, no_context, params, string_list, text,
};

const MODEL: &str = "gpt-4o";
const DENIED: &str = "The requested model 'gpt-4o' is not available for this API key, or the model name is invalid. Check the models available to you and try again.";
const AUTH_REQUIRED: &str = "Sampling requires an authenticated user context. Internal or unauthenticated sessions cannot trigger upstream-initiated model calls.";
const BUDGET: &str = "Budget has been exceeded! Current cost: 1.5, Max budget: 1.0";
const NO_CHOICES: &str = "LLM returned no choices for model 'gpt-4o'. This may indicate content filtering or a provider-side error.";
const MINIMAL: &str =
    r#"{"messages":[{"role":"user","content":{"type":"text","text":"hi"}}],"maxTokens":8}"#;

fn field(body: &RequestData, name: &str) -> String {
    serde_json::to_string(body.get(name).unwrap()).unwrap()
}

fn text_choice(content: &str) -> ChatChoice {
    ChatChoice {
        index: 0,
        message: AssistantMessage {
            role: "assistant".to_owned(),
            content: Some(content.to_owned()),
            tool_calls: None,
            annotations: None,
            audio: None,
            refusal: None,
            provider_specific_fields: MessageProviderFields::default(),
        },
        finish_reason: Some("stop".to_owned()),
        logprobs: None,
        provider_specific_fields: BTreeMap::new(),
    }
}

fn script_completion(harness: &Harness, choices: Vec<ChatChoice>) {
    let response = ChatResponse {
        id: "cmpl-1".to_owned(),
        object: "chat.completion".to_owned(),
        created: 0,
        model: MODEL.to_owned(),
        choices,
        usage: ChatUsage::default(),
        system_fingerprint: None,
        service_tier: None,
    };
    *harness.pipeline.completion.lock().unwrap() = Some(response);
}

fn body_of(harness: &Harness) -> RequestData {
    let completed = harness.pipeline.completed.lock().unwrap();
    completed.as_ref().unwrap().clone()
}

#[tokio::test]
async fn unauthenticated_request_is_refused() {
    let harness = Harness::default();
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let request = params(MINIMAL);
    let response = handle_create_message(&wiring, &no_context(), &request, None)
        .await
        .unwrap();
    assert_eq!(
        response,
        SamplingResponse::Error(SamplingErrorData {
            code: -1,
            message: AUTH_REQUIRED.to_owned(),
        })
    );
}

#[tokio::test]
async fn unresolved_model_is_wrapped_as_a_sampling_failure() {
    let harness = {
        let mut built = Harness::default();
        built.default_model = None;
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("user_id", text("user-1"))]);
    let request = params(MINIMAL);
    let response = handle_create_message(&wiring, &no_context(), &request, Some(&caller))
        .await
        .unwrap();
    assert_eq!(
        response,
        SamplingResponse::Error(SamplingErrorData {
            code: -1,
            message: "Sampling failed: no model could be resolved for MCP sampling; set \
                      default_mcp_sampling_model in the configuration"
                .to_owned(),
        })
    );
}

#[tokio::test]
async fn access_denial_wins_before_the_budget_check() {
    let harness = Harness::default();
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    *harness.budget.denial.lock().unwrap() = Some(BUDGET.to_owned());
    let caller = keyed(&[("models", string_list(&["other"]))]);
    let request = params(MINIMAL);
    let response = handle_create_message(&wiring, &no_context(), &request, Some(&caller))
        .await
        .unwrap();
    assert_eq!(
        response,
        SamplingResponse::Error(SamplingErrorData {
            code: -1,
            message: DENIED.to_owned(),
        })
    );
    assert!(harness.budget.observed.lock().unwrap().bodies.is_empty());
    assert!(harness.pipeline.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn budget_denial_wins_before_the_pipeline_runs() {
    let harness = Harness::default();
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    *harness.budget.denial.lock().unwrap() = Some(BUDGET.to_owned());
    let caller = keyed(&[("user_id", text("user-1"))]);
    let request = params(MINIMAL);
    let response = handle_create_message(&wiring, &no_context(), &request, Some(&caller))
        .await
        .unwrap();
    assert_eq!(
        response,
        SamplingResponse::Error(SamplingErrorData {
            code: -1,
            message: format!("Sampling denied: {BUDGET}"),
        })
    );
    assert!(harness.pipeline.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn completion_kwargs_carry_every_field() {
    let harness = Harness::default();
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    script_completion(&harness, vec![text_choice("hello")]);
    let caller = keyed(&[("user_id", text("user-1"))]);
    let request = params(
        r#"{"messages":[{"role":"user","content":{"type":"text","text":"hi"}}],
            "maxTokens":64,
            "systemPrompt":"sys",
            "temperature":0.5,
            "stopSequences":["STOP"],
            "metadata":{"trace":"t-1"},
            "tools":[{"name":"lookup","description":"find","inputSchema":{"type":"object"}}],
            "toolChoice":{"mode":"auto"}}"#,
    );
    let response = handle_create_message(&wiring, &no_context(), &request, Some(&caller))
        .await
        .unwrap();
    let SamplingResponse::Message(result) = response else {
        panic!("a scripted completion answers with a message");
    };
    assert_eq!(
        result.content,
        McpContentBlock::Text {
            text: "hello".to_owned()
        }
    );
    assert_eq!(result.model, MODEL);
    assert_eq!(result.stop_reason, StopReason::EndTurn);
    assert_eq!(
        *harness.pipeline.calls.lock().unwrap(),
        vec!["enrich", "guardrails", "complete"]
    );
    let body = body_of(&harness);
    assert_eq!(field(&body, "model"), "\"gpt-4o\"");
    assert_eq!(field(&body, "max_tokens"), "64");
    assert_eq!(field(&body, "temperature"), "0.5");
    assert_eq!(field(&body, "stop"), "[\"STOP\"]");
    assert_eq!(field(&body, "user"), "\"user-1\"");
    assert_eq!(
        field(&body, "messages"),
        "[{\"role\":\"system\",\"content\":\"sys\"},{\"role\":\"user\",\"content\":\"hi\"}]"
    );
    assert_eq!(
        field(&body, "tools"),
        "[{\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"description\":\"find\",\"parameters\":{\"type\":\"object\"}}}]"
    );
    assert_eq!(field(&body, "tool_choice"), "\"auto\"");
    assert_eq!(
        field(&body, "metadata"),
        "{\"mcp_metadata\":{\"trace\":\"t-1\"}}"
    );
}

#[tokio::test]
async fn absent_optionals_are_left_out_of_the_completion() {
    let harness = Harness::default();
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    script_completion(&harness, vec![text_choice("hello")]);
    let caller = keyed(&[("user_id", text("user-1"))]);
    let request = params(
        r#"{"messages":[{"role":"user","content":{"type":"text","text":"hi"}}],
            "maxTokens":8,
            "stopSequences":[]}"#,
    );
    handle_create_message(&wiring, &no_context(), &request, Some(&caller))
        .await
        .unwrap();
    let body = body_of(&harness);
    assert_eq!(
        field(&body, "messages"),
        "[{\"role\":\"user\",\"content\":\"hi\"}]"
    );
    assert_eq!(field(&body, "metadata"), "{}");
    assert_eq!(field(&body, "user"), "\"user-1\"");
    assert!(body.get("temperature").is_none());
    assert!(body.get("stop").is_none());
    assert!(body.get("tools").is_none());
    assert!(body.get("tool_choice").is_none());
}

#[tokio::test]
async fn guardrail_exception_is_propagated() {
    let harness = {
        let mut built = Harness::default();
        built.pipeline.propagated = Some("guardrails exploded");
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("user_id", text("user-1"))]);
    let request = params(MINIMAL);
    let error = handle_create_message(&wiring, &no_context(), &request, Some(&caller))
        .await
        .unwrap_err();
    assert_eq!(error.message, "guardrails exploded");
}

#[tokio::test]
async fn guardrail_failure_is_wrapped_as_a_sampling_failure() {
    let harness = {
        let mut built = Harness::default();
        built.pipeline.guardrail_failed = Some("guardrail rejected");
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("user_id", text("user-1"))]);
    let request = params(MINIMAL);
    let response = handle_create_message(&wiring, &no_context(), &request, Some(&caller))
        .await
        .unwrap();
    assert_eq!(
        response,
        SamplingResponse::Error(SamplingErrorData {
            code: -1,
            message: "Sampling failed: guardrail rejected".to_owned(),
        })
    );
    assert_eq!(
        *harness.pipeline.calls.lock().unwrap(),
        vec!["enrich", "guardrails"]
    );
}

#[tokio::test]
async fn router_model_names_win_over_the_model_list() {
    let harness = {
        let mut built = Harness::default();
        built.router_names = vec!["router-a".to_owned()];
        built.model_list_names = vec!["list-b".to_owned()];
        built.default_model = None;
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    script_completion(&harness, vec![text_choice("hello")]);
    let caller = keyed(&[("user_id", text("user-1"))]);
    let request = params(MINIMAL);
    handle_create_message(&wiring, &no_context(), &request, Some(&caller))
        .await
        .unwrap();
    assert_eq!(field(&body_of(&harness), "model"), "\"router-a\"");
}

#[tokio::test]
async fn model_list_names_resolve_when_the_router_names_none() {
    let harness = {
        let mut built = Harness::default();
        built.model_list_names = vec!["list-b".to_owned()];
        built.default_model = None;
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    script_completion(&harness, vec![text_choice("hello")]);
    let caller = keyed(&[("user_id", text("user-1"))]);
    let request = params(MINIMAL);
    handle_create_message(&wiring, &no_context(), &request, Some(&caller))
        .await
        .unwrap();
    assert_eq!(field(&body_of(&harness), "model"), "\"list-b\"");
}

#[tokio::test]
async fn a_hint_resolves_a_model_from_the_catalog() {
    let harness = {
        let mut built = Harness::default();
        built.router_names = vec!["claude-3".to_owned()];
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    script_completion(&harness, vec![text_choice("hello")]);
    let caller = keyed(&[("user_id", text("user-1"))]);
    let request = params(
        r#"{"messages":[{"role":"user","content":{"type":"text","text":"hi"}}],
            "maxTokens":8,
            "modelPreferences":{"hints":[{"name":"claude"}]}}"#,
    );
    handle_create_message(&wiring, &no_context(), &request, Some(&caller))
        .await
        .unwrap();
    assert_eq!(field(&body_of(&harness), "model"), "\"claude-3\"");
}

#[tokio::test]
async fn a_completion_without_choices_is_an_error_response() {
    let harness = Harness::default();
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    script_completion(&harness, Vec::new());
    let caller = keyed(&[("user_id", text("user-1"))]);
    let request = params(MINIMAL);
    let response = handle_create_message(&wiring, &no_context(), &request, Some(&caller))
        .await
        .unwrap();
    assert_eq!(
        response,
        SamplingResponse::Error(SamplingErrorData {
            code: -1,
            message: NO_CHOICES.to_owned(),
        })
    );
}
