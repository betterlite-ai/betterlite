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
        prompt_variables: Some(JsonObject::from([(
            "age".to_owned(),
            Json::Text("private-value".to_owned()),
        )])),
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
    use crate::guardrails::callback_caps::errors::{PreCallHookError, ProxyHookError};
    use betterlite_core::api::responses_provider_selection::prompting::{
        PromptManagerError, PromptRuntimeError,
    };
    let init = PromptRuntimeError::UnknownIntegration("private".to_owned());
    let failure = PreCallHookError::from(PromptManagerError::from(init));
    assert!(
        matches!(&failure,PreCallHookError::Prompt(error) if matches!(error.source.as_deref(),Some(PromptRuntimeError::UnknownIntegration(_))))
    );
    let proxy = ProxyHookError::from(failure);
    assert!(matches!(proxy, ProxyHookError::Http { status: 500, .. }));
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

#[tokio::test]
async fn registered_validation_returns_bad_request_before_dispatch() {
    use super::{ANSWER, CONFIG, answering, boot, chat, key, provider_calls, stop};
    let proxy = boot(CONFIG, &[], key("{}"), answering(ANSWER)).await;
    let mut prompt = greeting("Private");
    prompt.litellm_params.dotprompt_content =
        Some("---\ninput:\n  schema:\n    name: integer\n---\nSystem: Greet {{name}}".to_owned());
    register(&proxy.state, &prompt).await;
    let data = r#"{"model":"limited-chat","messages":[{"role":"user","content":"and you?"}],"prompt_id":"greeting","prompt_variables":{"name":"private-value"}}"#;
    let failed = chat(&proxy, data).await;
    assert_eq!(failed.status.as_u16(), 400, "{}", failed.text);
    assert!(!failed.text.contains("private-value"));
    assert!(!failed.text.contains("greeting"));
    assert_eq!(provider_calls(&proxy), 0);
    stop(&proxy).await;
}

#[tokio::test]
async fn registered_transport_failure_is_a_redacted_bad_gateway() {
    use super::{ANSWER, CONFIG, answering, boot, chat, key, provider_calls, stop};
    use betterlite_test_ports::refused_port::RefusedPort;
    let refused = RefusedPort::bind().unwrap();
    let proxy = boot(CONFIG, &[], key("{}"), answering(ANSWER)).await;
    let prompt = serde_json::from_str(&format!(r#"{{"prompt_id":"external","litellm_params":{{"prompt_id":"private-id","prompt_integration":"generic_prompt_management","api_base":"http://{}","api_key":"private-token"}}}}"#,refused.address)).unwrap();
    register(&proxy.state, &prompt).await;
    let data = r#"{"model":"limited-chat","messages":[{"role":"user","content":"hello"}],"prompt_id":"external"}"#;
    let failed = chat(&proxy, data).await;
    assert_eq!(failed.status.as_u16(), 502, "{}", failed.text);
    assert!(!failed.text.contains("private"));
    assert!(!failed.text.contains(&refused.address.to_string()));
    assert_eq!(provider_calls(&proxy), 0);
    stop(&proxy).await;
}

#[test]
fn gitlab_repository_failure_is_a_plain_proxy_error() {
    use betterlite_core::api::responses_provider_selection::prompting::{
        PromptFactoryError, PromptRuntimeError,
    };
    use betterlite_error::error::ErrorClass;
    use betterlite_prompts::gitlab_client::error::{FetchFailure, GitLabClientError};
    use betterlite_prompts::gitlab_prompt_compiler::error::{CompileError, GetPromptError};
    use betterlite_prompts::gitlab_templates::error::{LoadFailure, ManagerError};
    use betterlite_prompts::orchestration::prompt_orchestration::PromptOrchestrationError;
    use betterlite_router_ports::completion_ports::prompts::PromptFailure;
    use betterlite_sdk::router_completion::types::RouterError;
    let fetch = GitLabClientError::Fetch {
        file_path: "private".to_owned(),
        source: FetchFailure::Status(503),
    };
    let load = ManagerError::Load {
        prompt_id: "private".to_owned(),
        source: LoadFailure::Fetch(fetch),
    };
    let cause = CompileError::Compile {
        prompt_id: "private".to_owned(),
        source: GetPromptError::Manager(load),
    };
    let source = PromptRuntimeError::Compile(PromptOrchestrationError::Compile {
        prompt_id: "private".to_owned(),
        source: PromptFactoryError::GitLab(Box::new(cause)),
    });
    let mapped = RouterError::from(PromptFailure {
        source: Box::new(source),
    });
    assert!(matches!(mapped.class, ErrorClass::Unclassified(_)));
    assert_eq!(mapped.class.metadata().status_code, 500);
    assert!(!mapped.to_string().contains("private"));
}
