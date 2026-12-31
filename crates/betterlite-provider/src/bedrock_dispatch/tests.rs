#![cfg(test)]

use super::gateway::stream_failure::stream_error;
use super::gateway::{classified, service_failure};
use super::wire::{auth_failure, mantle_failure};
use super::{BedrockChat, BedrockChatRequest, Call, Globals, compose, legacy, messages};
use crate::azure_dispatch::call::Composition;
use crate::operation::{OperationError, OperationRequest};
use crate::prepared::deployment::Deployment;
use crate::provider::{Adapter as _, Provider};
use betterlite_bedrock::model_routes::{BedrockRoute, ParamMap, ParamValue};
use betterlite_bedrock::{
    mantle_settings::error::MantleSettingsError, openai_invoke::auth::AuthError,
    signing::error::SigningError,
};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::sections::{bedrock_mantle_inputs, bedrock_nova_chat};
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_error::envelope::WireField;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}
fn call(model: &str) -> Call {
    let mut input = Call::default();
    model.clone_into(&mut input.plan.model);
    input
}

#[rstest]
#[case::converse_route_dispatch(converse)]
#[case::invoke_route_dispatch(invoke)]
#[case::runtime_chat_route(runtime)]
#[case::native_messages_route(native)]
#[case::mantle_provider_route(mantle)]
#[case::nova_provider_route(nova)]
#[case::installed_agent_operation(agent)]
#[case::unknown_model_invoke_fallback(unknown)]
#[case::bedrock_provider_dispatch_http(http)]
#[case::chat_config_selector(selector)]
#[case::legacy_boto_credentials(boto)]
fn bedrock_dispatch_cases(#[case] exercise: fn()) {
    exercise();
}

fn converse() {
    let mut input = call("chat_completions/openai.gpt-oss-20b");
    input.plan.request_params.insert(
        "top_k".to_owned(),
        ParamValue::Number(serde_json::Number::from(3_i32)),
    );
    input.headers.insert("some".to_owned(), "header".to_owned());
    let mut globals = Globals::default();
    globals
        .prompts
        .insert("key".to_owned(), ParamValue::Bool(true));
    let out = compose(input.clone(), &globals, &catalog()).unwrap();
    assert_eq!(out.route, BedrockRoute::Converse);
    assert_eq!(out.model, "openai.gpt-oss-20b");
    assert_eq!(out.headers, input.headers);
    assert_eq!(out.prompts, globals.prompts);
    input.plan.additional_drop_params.push("top_k".to_owned());
    assert_eq!(
        compose(input, &globals, &catalog()).unwrap().route,
        BedrockRoute::ChatCompletions
    );
}
fn invoke() {
    let mut globals = Globals::default();
    globals
        .prompts
        .insert("key".to_owned(), ParamValue::Bool(true));
    let direct = compose(call("invoke/foo"), &globals, &catalog()).unwrap();
    assert_eq!(direct.model, "invoke/foo");
    assert!(direct.prompts.is_empty());
    assert!(!direct.shared_session.0);
    assert!(!direct.explicit_config.0);
    let nested = compose(
        call("converse_like/x/converse_like/y"),
        &globals,
        &catalog(),
    )
    .unwrap();
    assert_eq!(nested.model, "x/y");
    assert!(!nested.shared_session.0);
    assert!(!nested.explicit_config.0);
}
fn runtime() {
    let direct = call("openai/openai.gpt-oss-20b");
    let chat = call("chat_completions/openai.gpt-oss-20b");
    let globals = Globals::default();
    let models = catalog();
    let invoke_config = compose(direct, &globals, &models).unwrap();
    let runtime_config = compose(chat, &globals, &models).unwrap();
    assert_eq!(invoke_config.tag, Tag::OpenAi);
    assert_eq!(invoke_config.model, "openai/openai.gpt-oss-20b");
    assert_eq!(runtime_config.tag, Tag::RuntimeChatCompletions);
    assert_eq!(runtime_config.model, "chat_completions/openai.gpt-oss-20b");
}
fn native() {
    assert!(messages("converse/claude").unwrap().is_none());
    assert!(messages("Claude").unwrap().is_none());
    let claude = messages("any-claude").unwrap().unwrap();
    assert_eq!(
        claude.tag.class_name(),
        "AmazonAnthropicClaudeMessagesConfig"
    );
    let mantle = messages("mantle/claude").unwrap().unwrap();
    assert_eq!(mantle.tag.class_name(), "AmazonMantleMessagesConfig");
    let platform = messages("claude_platform/claude").unwrap().unwrap();
    assert_eq!(
        platform.tag.class_name(),
        "BedrockClaudePlatformMessagesConfig"
    );
}
fn mantle() {
    let mut input = call("gpt");
    input.provider = BedrockChat::Mantle;
    let default = compose(input.clone(), &Globals::default(), &catalog()).unwrap();
    assert_eq!(
        default.api_base.as_deref(),
        Some("https://bedrock-mantle.us-east-1.api.aws/v1")
    );
    let mut globals = Globals {
        api_base: Some("global".to_owned()),
        api_key: Some(SecretString::from("global")),
        nova: bedrock_nova_chat::Settings::default(),
        mantle: bedrock_mantle_inputs::Settings::default(),
        headers: BTreeMap::new(),
        prompts: ParamMap::new(),
    };
    globals
        .headers
        .insert("x-test".to_owned(), "default".to_owned());
    globals.mantle.api_base = Some("env".to_owned());
    let out = compose(input.clone(), &globals, &catalog()).unwrap();
    assert_eq!(out.api_base, globals.mantle.api_base);
    assert_eq!(out.headers, globals.headers);
    assert!(out.shared_session.0);
    assert_eq!(out.api_key.unwrap().expose_secret(), "global");
    input.plan.api_base = Some("explicit".to_owned());
    input
        .headers
        .insert("x-test".to_owned(), "caller".to_owned());
    let explicit = compose(input.clone(), &globals, &catalog()).unwrap();
    assert_eq!(explicit.api_base, input.plan.api_base);
    assert_eq!(explicit.headers, input.headers);
}

#[test]
fn mantle_key_precedence() {
    let mut input = call("openai.gpt-oss-20b");
    input.provider = BedrockChat::Mantle;
    let mut globals = Globals {
        api_base: Some("https://global.example/v1".to_owned()),
        api_key: Some(SecretString::from("global")),
        nova: bedrock_nova_chat::Settings::default(),
        mantle: bedrock_mantle_inputs::Settings::default(),
        headers: BTreeMap::new(),
        prompts: ParamMap::new(),
    };
    globals.mantle.aws_bearer_token = Some(SecretString::from("aws"));
    let aws = compose(input.clone(), &globals, &catalog()).unwrap();
    assert_eq!(
        aws.api_base.as_deref(),
        Some("https://bedrock-mantle.us-east-1.api.aws/v1")
    );
    assert_eq!(aws.api_key.unwrap().expose_secret(), "aws");
    globals.mantle.api_base = Some("https://mantle.example/v1".to_owned());
    globals.mantle.api_key = Some(SecretString::from("mantle"));
    let env = compose(input.clone(), &globals, &catalog()).unwrap();
    assert_eq!(env.api_base, globals.mantle.api_base);
    assert_eq!(env.api_key.unwrap().expose_secret(), "mantle");
    input.plan.api_base = Some("https://explicit.example/v1".to_owned());
    input.api_key = Some(SecretString::from("explicit"));
    let explicit = compose(input.clone(), &globals, &catalog()).unwrap();
    assert_eq!(explicit.api_base, input.plan.api_base);
    assert_eq!(explicit.api_key.unwrap().expose_secret(), "explicit");
}

#[rstest]
#[case::prefix(None, "us-west-2")]
#[case::deployment(Some("eu-central-1"), "eu-central-1")]
fn mantle_composed_endpoint(#[case] region: Option<&str>, #[case] expected: &str) {
    let mut input = call("us-west-2/openai.gpt-oss-20b");
    input.provider = BedrockChat::Mantle;
    input.plan.aws_region_name = region.map(str::to_owned);
    input.plan.settings.aws_region_name = Some("eu-west-1".to_owned());
    let result = compose(input, &Globals::default(), &catalog()).unwrap();
    assert_eq!(result.model, "openai.gpt-oss-20b");
    assert_eq!(
        result.api_base.unwrap(),
        format!("https://bedrock-mantle.{expected}.api.aws/v1")
    );
}

#[test]
fn mantle_environment_region() {
    let mut input = call("openai.gpt-oss-20b");
    input.provider = BedrockChat::Mantle;
    input.plan.settings.aws_region_name = Some("eu-west-1".to_owned());
    let mut globals = Globals::default();
    let from_aws = compose(input.clone(), &globals, &catalog()).unwrap();
    assert_eq!(
        from_aws.api_base.as_deref(),
        Some("https://bedrock-mantle.eu-west-1.api.aws/v1")
    );
    globals.mantle.region = Some("us-west-2".to_owned());
    let from_mantle = compose(input, &globals, &catalog()).unwrap();
    assert_eq!(
        from_mantle.api_base.as_deref(),
        Some("https://bedrock-mantle.us-west-2.api.aws/v1")
    );
}

fn nova() {
    let mut input = call("nova");
    input.provider = BedrockChat::Nova;
    input
        .headers
        .insert("header".to_owned(), "caller".to_owned());
    let mut globals = Globals {
        api_base: None,
        api_key: Some(SecretString::from("global")),
        nova: bedrock_nova_chat::Settings::default(),
        mantle: bedrock_mantle_inputs::Settings::default(),
        headers: BTreeMap::new(),
        prompts: ParamMap::new(),
    };
    globals.nova.api_key_environment = Some(SecretString::from("env"));
    let out = compose(input.clone(), &globals, &catalog()).unwrap();
    assert_eq!(
        out.api_base.as_deref(),
        Some("https://api.nova.amazon.com/v1")
    );
    assert_eq!(out.api_key.unwrap().expose_secret(), "env");
    assert!(out.headers.is_empty());
    globals.nova.amazon_nova_api_key = Some(SecretString::from("nova"));
    let direct = compose(input, &globals, &catalog()).unwrap();
    assert_eq!(direct.api_key.unwrap().expose_secret(), "nova");
}
fn agent() {
    let globals = Globals::default();
    assert_eq!(
        compose(call("agentcore/test"), &globals, &catalog())
            .unwrap()
            .tag,
        Tag::AgentCore
    );
    assert_eq!(
        compose(call("agent/id/alias"), &globals, &catalog())
            .unwrap()
            .tag,
        Tag::InvokeAgent
    );
    let out = compose(call("claude_platform/test"), &globals, &catalog()).unwrap();
    assert!(out.explicit_config.0 && out.shared_session.0);
    assert_eq!(out.model, "test");
    assert_eq!(out.tag, Tag::ClaudePlatform);
}
fn unknown() {
    let out = compose(call("future.model"), &Globals::default(), &catalog()).unwrap();
    assert_eq!(out.route, BedrockRoute::Invoke);
    assert_eq!(out.tag, Tag::Invoke);
}
fn http() {
    let registered = Provider::from_slug("bedrock", &Arc::new(Composition::default())).unwrap();
    assert_eq!(registered, Provider::BedrockChat(BedrockChat::Runtime));
    execution::http_dispatch();
}

#[rstest]
#[case::mantle("bedrock_mantle", BedrockChat::Mantle)]
#[case::nova("amazon_nova", BedrockChat::Nova)]
fn separate_provider(#[case] slug: &str, #[case] provider: BedrockChat) {
    assert_eq!(
        Provider::from_slug(slug, &Arc::new(Composition::default())).unwrap(),
        Provider::BedrockChat(provider)
    );
}

fn selector() {
    let globals = Globals::default();
    let models = catalog();
    let legacy = compose(call("anthropic.claude-v2"), &globals, &models).unwrap();
    let modern = compose(call("anthropic.claude-3"), &globals, &models).unwrap();
    assert_eq!(legacy.tag, Tag::Anthropic);
    assert_eq!(modern.tag, Tag::AnthropicClaude);
}

fn boto() {
    let mut settings = AwsSettings {
        region_name: Some(String::new()),
        secret_access_key: Some(SecretString::from("old")),
        access_key_id: None,
        session_token: None,
        session_name: None,
        profile_name: None,
        role_name: None,
        web_identity_token: None,
        sts_endpoint: None,
        external_id: None,
        session_tags: None,
        role_arn: None,
        web_identity_token_file: None,
        bearer_token: None,
    };
    let mut client = Some(|| {
        Ok(legacy::Frozen {
            access_key: Some(SecretString::from("new")),
            secret_key: Some(SecretString::from("")),
            token: Some(SecretString::from("token")),
            region: Some("us-east-1".to_owned()),
        })
    });
    legacy::extract(&mut client, &mut settings).unwrap();
    assert!(client.is_none());
    assert_eq!(settings.access_key_id.unwrap().expose_secret(), "new");
    assert_eq!(settings.secret_access_key.unwrap().expose_secret(), "old");
    assert_eq!(settings.session_token.unwrap().expose_secret(), "token");
    assert_eq!(settings.region_name.as_deref(), Some(""));
}
#[test]
fn bedrock_provider_unsupported_operation() {
    let deployment =
        Deployment::from_params(serde_json::from_str(r#"{"model":"bedrock/test"}"#).unwrap())
            .unwrap();
    let err = BedrockChat::Runtime
        .prepare(
            &OperationRequest::BedrockChat(BedrockChatRequest),
            &deployment,
            &catalog(),
        )
        .unwrap_err();
    assert!(matches!(err, OperationError::UnsupportedOperation { .. }));
}
#[test]
fn bedrock_provider_secret_safe_failure() {
    let mut input = call("invoke/moonshot.foo");
    input.plan.aws_region_name = Some("invalid region!".to_owned());
    input.api_key = Some(SecretString::from("private-secret"));
    let err = compose(input, &Globals::default(), &catalog()).unwrap_err();
    assert!(!format!("{err:?} {err}").contains("private-secret"));
    let mut client = Some(|| Err(legacy::ExtractionError));
    let failure = legacy::extract(&mut client, &mut AwsSettings::default()).unwrap_err();
    assert!(client.is_none());
    assert!(!format!("{failure:?}").contains("private-secret"));
}

#[test]
fn signing_failures() {
    let absent = auth_failure(AuthError::Signing(SigningError::NoCredentials));
    let failure = service_failure(&absent).unwrap();
    assert_eq!(failure.status, 401);
    assert!(format!("{failure:?}").contains("401"));
    let response = failure.response();
    assert_eq!(response.status, 401);
    let body = String::from_utf8(response.body).unwrap();
    assert!(body.contains("authentication_error"));
    assert!(body.contains(r#""code":"401""#));
    assert!(body.contains(r#""param":null"#));
    assert!(body.contains("Bedrock service failure (401)"));
    assert!(!body.contains("Unable to locate credentials"));
    assert!(matches!(
        failure
            .cause
            .get_ref()
            .unwrap()
            .downcast_ref::<SigningError>(),
        Some(SigningError::NoCredentials)
    ));
    let region = mantle_failure(MantleSettingsError::Auth {
        source: Box::new(SigningError::MissingRegion),
    });
    assert_eq!(service_failure(&region).unwrap().status, 400);
    let rejected = mantle_failure(MantleSettingsError::Field { field: "api_base" });
    assert!(matches!(rejected, OperationError::Parameters { .. }));
}

#[test]
fn unavailable_adapter_error() {
    let error = super::gateway::unavailable();
    assert!(matches!(error, OperationError::UnavailableAdapter { .. }));
}

#[test]
fn exception_status_mapping() {
    let error = stream_error("bedrock", "model", 422, "private-value");
    assert_eq!(error.status, 422);
    assert_eq!(error.body.error.error_type, WireField::Null);
    let throttled = stream_error("bedrock", "model", 400, "ThrottlingException");
    assert_eq!(throttled.status, 429);
    assert_eq!(stream_error("bedrock", "model", 500, "").status, 503);
    assert_eq!(stream_error("bedrock", "model", 502, "").status, 502);
}

#[test]
fn timeout_cause() {
    let source = MantleSettingsError::Field {
        field: "private-value",
    };
    let error = classified(Some(408), source);
    let failure = service_failure(&error).unwrap();
    assert_eq!(failure.response().status, 408);
    assert!(!format!("{failure:?} {error}").contains("private-value"));
    assert!(matches!(
        failure
            .cause
            .get_ref()
            .unwrap()
            .downcast_ref::<MantleSettingsError>(),
        Some(MantleSettingsError::Field {
            field: "private-value"
        })
    ));
}

mod bindings;
pub(crate) mod execution;
mod families;
mod live_environment;
mod live_mantle;
mod live_platform;
mod replies;
mod requests;
mod usage;

#[tokio::test]
async fn text_headers() {
    use crate::prepared::tests::text_headers as fixture;

    use crate::prepared::PreparedRequest;
    use betterlite_openai::text_completion_execution::http::headers::HeaderSecret;
    let inputs = execution::deployment();
    let operation = fixture::chat(&inputs.model);
    let mut supplied = fixture::supplied(&operation);
    supplied.merged.insert(
        String::from("x-amz-meta-trace"),
        HeaderSecret(SecretString::from("signed-trace")),
    );
    let prepared = supplied
        .scope(async {
            BedrockChat::Runtime
                .prepare(&operation, &inputs, &catalog())
                .unwrap()
        })
        .await;
    let PreparedRequest::BedrockChat(retained) = &prepared else {
        panic!("expected Bedrock")
    };
    fixture::private(&retained.0.chat.request);
    assert!(!retained.0.completion.optional.contains_key("extra_headers"));
    fixture::clean(&serde_json::to_vec(&retained.0.completion.headers).unwrap());
    assert!(!retained.0.completion.headers.contains_key("x-trace"));
    let (_url, headers, body) = execution::signed_call(&inputs, prepared).await;
    let signature = headers["authorization"].to_str().unwrap();
    assert!(signature.contains("Credential=first-access/"));
    assert!(signature.contains("x-amz-meta-trace"));
    assert_eq!(headers["x-amz-meta-trace"], "signed-trace");
    fixture::wire(&headers, &serde_json::to_vec(&body).unwrap());
    execution::release_buffered_converse_plan().await;
}
