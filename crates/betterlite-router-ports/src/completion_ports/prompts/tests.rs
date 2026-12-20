#![cfg(test)]

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::prompt_dispatch::ports::{CompilePromptCall, CompiledPrompt};
use betterlite_sdk::router_completion::ports::FallbackRuns;
use betterlite_sdk::router_completion::types::{AsyncAnswer, PromptCalls, RouterError};
use rstest::rstest;
use serde_json::Number;

use super::{PromptCompiler, UnmanagedPrompts};
use crate::completion_ports::tests::support::{
    Target, Walks, chat_request, completion, lock, text, two_deployments,
};

// A prompt backend that renames the model, so a case picks the leg the factory ends in.
struct Renamed(&'static str);

#[async_trait]
impl PromptCompiler for Renamed {
    async fn compile(&self, call: CompilePromptCall<'_>) -> Result<CompiledPrompt, RouterError> {
        Ok(CompiledPrompt {
            model: self.0.to_owned(),
            messages: call.messages.to_vec(),
            optional_params: JsonObject::new(),
        })
    }
}

#[tokio::test]
async fn unmanaged_returns_inputs() {
    let messages = vec![text("hi")];
    let params = JsonObject::from([(
        String::from("temperature"),
        Json::Number(Number::from(1_u8)),
    )]);
    let request = JsonObject::new();
    let prompt_id = text("greeting");
    let compiled = UnmanagedPrompts
        .compile(CompilePromptCall {
            model: "openai/gpt-4o",
            messages: &messages,
            non_default_params: &params,
            prompt_id: Some(&prompt_id),
            prompt_variables: None,
            prompt_label: None,
            request: &request,
            injected_for_every_deployment: true,
        })
        .await
        .unwrap();
    let expected = CompiledPrompt {
        model: String::from("openai/gpt-4o"),
        messages,
        optional_params: params,
    };
    assert_eq!(compiled, expected);
}

#[rstest]
#[case::direct("openai/gpt-4o-direct", 1, 0, "answered")]
#[case::routed("chat", 0, 1, "walked")]
#[tokio::test]
async fn factory_reaches_prompt_calls(
    #[case] compiled: &'static str,
    #[case] direct_calls: usize,
    #[case] walks: usize,
    #[case] answer: &str,
) {
    let target = Arc::new(Target::default());
    let walked = Arc::new(Walks::default());
    let walk: Arc<dyn FallbackRuns> = Arc::<Walks>::clone(&walked);
    let compiler = Arc::new(Renamed(compiled));
    let router = completion(two_deployments(), Arc::clone(&target), walk, compiler);
    let mut request = chat_request("chat");
    request.insert(String::from("prompt_id"), text("greeting"));
    request.insert(String::from("original_function"), text("_acompletion"));
    let calls = PromptCalls(&router);
    let reply = router.parts.prompts.factory(calls, request).await.unwrap();
    let sent = lock(&target.seen).clone();
    assert_eq!(sent.len(), direct_calls);
    assert!(
        sent.iter()
            .all(|call| !call.contains_key("original_function"))
    );
    assert!(
        sent.iter()
            .all(|call| call.get("model") == Some(&text(compiled)))
    );
    let routed = lock(&walked.0).clone();
    assert_eq!(routed.len(), walks);
    assert!(
        routed
            .iter()
            .all(|call| call.get("model") == Some(&text(compiled)))
    );
    let kept = text("_acompletion");
    assert!(
        routed
            .iter()
            .all(|call| call.get("original_function") == Some(&kept))
    );
    let AsyncAnswer::Response(body) = reply else {
        panic!("both legs answer with a response");
    };
    assert_eq!(*body, text(answer));
}

#[tokio::test]
async fn plain_groups_are_unmanaged() {
    let router = completion(
        two_deployments(),
        Arc::new(Target::default()),
        Arc::new(Walks::default()),
        Arc::new(UnmanagedPrompts),
    );
    assert!(!router.parts.prompts.is_prompt_management_model("chat"));
    assert!(!router.parts.prompts.is_prompt_management_model("missing"));
}
