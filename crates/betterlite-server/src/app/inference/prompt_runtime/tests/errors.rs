use super::{NO_PROMPTS, configured, greeting, register};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

#[tokio::test]
async fn sdk_maps_the_typed_compile_failure() {
    use crate::app::inference::completion_target::Client;
    use betterlite_core::api::responses_provider_selection::prompting::PromptRuntimeError;
    use betterlite_sdk::completion_call::error::{CompletionCallError, into_call_error};
    use betterlite_sdk::completion_request::error::CompletionRequestError;
    use betterlite_sdk::completion_request::ports::{PromptManagement as _, PromptRequest};
    let state = configured(NO_PROMPTS);
    let mut prompt = greeting("Private");
    prompt.litellm_params.dotprompt_content =
        Some("---\ninput:\n  schema:\n    age: integer\n---\nUser: {{age}}".to_owned());
    register(&state, &prompt).await;
    let client = Client::from_server(&state).unwrap();
    let (_, _, port) = client.bridge();
    let request = PromptRequest {
        model: "openai/gpt-4".to_owned(),
        messages: Vec::new(),
        non_default_params: JsonObject::new(),
        prompt_id: Some("greeting".to_owned()),
        prompt_variables: Some(JsonObject::from([("age".to_owned(), Json::Bool(false))])),
        prompt_version: None,
        prompt_label: None,
    };
    let error = port.async_completion_prompt(request).await.unwrap_err();
    assert!(matches!(
        error.source.as_deref(),
        Some(PromptRuntimeError::Compile(_))
    ));
    assert_eq!(error.status_code, 400);
    let failure = CompletionCallError::Request(CompletionRequestError::PromptHook(error));
    let mapped = into_call_error(&failure, "gpt-4", "openai", &state.redactor);
    assert_eq!(mapped.class.metadata().status_code, 400);
    assert!(!mapped.to_string().contains("greeting"));
}

#[test]
fn proxy_maps_a_redacted_initialization_error() {
    use crate::guardrails::callback_caps::errors::ProxyHookError;
    use betterlite_core::api::responses_provider_selection::prompting::{
        PromptManagerError, PromptRuntimeError,
    };
    let init = PromptRuntimeError::UnknownIntegration("private".to_owned());
    let proxy = ProxyHookError::from(PromptManagerError::from(init));
    assert!(matches!(
        proxy,
        ProxyHookError::Provider { status: 500, .. }
    ));
    assert!(!proxy.to_string().contains("private"));
}

#[test]
fn transport_failures_are_distinct_from_invalid_templates() {
    use betterlite_core::api::responses_provider_selection::prompting::{
        PromptFactoryError, PromptRuntimeError,
    };
    use betterlite_models::generic_prompt_api::error::{PromptCompileError, PromptFetchError};
    use betterlite_prompts::orchestration::prompt_orchestration::PromptOrchestrationError;
    use betterlite_router_ports::completion_ports::prompts::PromptFailure;
    use betterlite_sdk::router_completion::types::RouterError;
    use std::io;
    let id = String::from("private-id");
    let fetch = PromptFetchError::Transport {
        prompt_id: id.clone(),
        source: io::Error::other("private backend"),
    };
    let compile = PromptCompileError::Fetch {
        prompt_id: id.clone(),
        source: fetch,
    };
    let source = PromptRuntimeError::Compile(PromptOrchestrationError::Compile {
        prompt_id: id,
        source: PromptFactoryError::Generic(compile),
    });
    let mapped = RouterError::from(PromptFailure {
        source: Box::new(source),
    });
    assert_eq!(mapped.class.metadata().status_code, 502);
    assert!(!mapped.to_string().contains("private"));
}

#[test]
fn a_missing_repository_template_is_a_request_error() {
    use betterlite_core::api::responses_create_call::deps::prompt_status;
    use betterlite_core::api::responses_provider_selection::prompting::{
        PromptFactoryError, PromptRuntimeError,
    };
    use betterlite_prompts::bitbucket::error::{BitBucketFailure, BitBucketPromptError};
    use betterlite_prompts::bitbucket_prompt_manager::error::ManagerError;
    use betterlite_prompts::orchestration::prompt_orchestration::PromptOrchestrationError;
    let cause = ManagerError::NotFound {
        template_id: "unknown".to_owned(),
    };
    let compile = BitBucketPromptError::Compile {
        prompt_id: "missing".to_owned(),
        source: BitBucketFailure::Manager(cause),
    };
    let failure = PromptRuntimeError::Compile(PromptOrchestrationError::Compile {
        prompt_id: "missing".to_owned(),
        source: PromptFactoryError::BitBucket(compile),
    });
    assert_eq!(prompt_status(&failure), 400);
}
