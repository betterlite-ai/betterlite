use super::{NO_PROMPTS, configured, greeting, register};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;

#[rstest]
#[case::invalid_variable("---\ninput:\n  schema:\n    age: integer\n---\nUser: {{age}}", 400)]
#[case::malformed_template("User: {{ private", 500)]
#[tokio::test]
async fn sdk_maps_the_typed_compile_failure(#[case] template: &str, #[case] status: u16) {
    use crate::app::inference::completion_target::Client;
    use betterlite_core::api::responses_provider_selection::prompting::PromptRuntimeError;
    use betterlite_sdk::completion_call::error::{CompletionCallError, into_call_error};
    use betterlite_sdk::completion_request::error::CompletionRequestError;
    use betterlite_sdk::completion_request::ports::{PromptManagement as _, PromptRequest};
    let state = configured(NO_PROMPTS);
    let mut prompt = greeting("Private");
    prompt.litellm_params.dotprompt_content = Some(template.to_owned());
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
    assert_eq!(error.status_code, status);
    let failure = CompletionCallError::Request(CompletionRequestError::PromptHook(error));
    let mapped = into_call_error(&failure, "gpt-4", "openai", &state.redactor);
    assert_eq!(mapped.class.metadata().status_code, status);
    let message = mapped.to_string();
    assert!(!message.contains("greeting"));
    assert!(!message.contains("private"));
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
fn generic_fetch_failure_preserves_the_proxy_status() {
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
    assert_eq!(mapped.class.metadata().status_code, 500);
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

#[rstest]
#[case::caller_variable("integer")]
#[case::schema_attribute("{type: integer}")]
#[tokio::test]
async fn registered_validation_returns_bad_request_before_dispatch(#[case] schema: &str) {
    use super::{ANSWER, CONFIG, answering, boot, chat, key, provider_calls, stop};
    let proxy = boot(CONFIG, &[], key("{}"), answering(ANSWER)).await;
    let mut prompt = greeting("Private");
    prompt.litellm_params.dotprompt_content = Some(format!(
        "---\ninput:\n  schema:\n    name: {schema}\n---\nSystem: Greet {{{{name}}}}"
    ));
    register(&proxy.state, &prompt).await;
    let data = r#"{"model":"limited-chat","messages":[{"role":"user","content":"and you?"}],"prompt_id":"greeting","prompt_variables":{"name":"private-value"}}"#;
    let failed = chat(&proxy, data).await;
    assert_eq!(failed.status.as_u16(), 400, "{}", failed.text);
    let body: JsonMap = serde_json::from_str(&failed.text).unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(body["error"]["param"].is_null());
    assert_eq!(body["error"]["code"], "400");
    assert!(!failed.text.contains("private-value"));
    assert!(!failed.text.contains("greeting"));
    assert_eq!(provider_calls(&proxy), 0);
    stop(&proxy).await;
}

fn assert_server_error(text: &str) {
    let body: JsonMap = serde_json::from_str(text).unwrap();
    let error = &body["error"];
    assert_eq!(error["type"], "internal_server_error", "{text}");
    assert!(error["param"].is_null(), "{text}");
    assert_eq!(error["code"], "500", "{text}");
    assert!(!text.contains("private"));
}

#[rstest]
#[case::registered("openai/gpt-4o-mini", "external")]
#[case::router(
    "gitlab/writer\n      custom_llm_provider: openai\n      prompt_id: default",
    "unrelated"
)]
#[tokio::test]
async fn generic_fetch_is_a_redacted_server_error(#[case] deployment: &str, #[case] id: &str) {
    use super::{ANSWER, CONFIG, answering, boot, chat, key, provider_calls, stop};
    use betterlite_test_ports::refused_port::RefusedPort;
    let refused = RefusedPort::bind().unwrap();
    let config = CONFIG.replace("openai/gpt-4o-mini", deployment);
    let proxy = boot(&config, &[], key("{}"), answering(ANSWER)).await;
    let prompt = serde_json::from_str(&format!(r#"{{"prompt_id":"external","litellm_params":{{"prompt_id":"private-id","prompt_integration":"generic_prompt_management","api_base":"http://{}","api_key":"private-token"}}}}"#,refused.address)).unwrap();
    register(&proxy.state, &prompt).await;
    let data = format!(
        r#"{{"model":"limited-chat","messages":[{{"role":"user","content":"hello"}}],"prompt_id":"{id}"}}"#
    );
    let failed = chat(&proxy, &data).await;
    assert_eq!(failed.status.as_u16(), 500, "{}", failed.text);
    assert_server_error(&failed.text);
    assert!(!failed.text.contains(&refused.address.to_string()));
    assert_eq!(provider_calls(&proxy), 0);
    stop(&proxy).await;
}

#[tokio::test]
async fn malformed_template_is_a_server_error() {
    use super::{ANSWER, CONFIG, answering, boot, chat, key, provider_calls, stop};
    let proxy = boot(CONFIG, &[], key("{}"), answering(ANSWER)).await;
    let mut prompt = greeting("Private");
    prompt.litellm_params.dotprompt_content = Some("User: {{ private".to_owned());
    register(&proxy.state, &prompt).await;
    let request = r#"{"model":"limited-chat","messages":[],"prompt_id":"greeting","prompt_variables":{"name":"Ada"}}"#;
    let response = chat(&proxy, request).await;
    assert_eq!(response.status.as_u16(), 500, "{}", response.text);
    assert_server_error(&response.text);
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
