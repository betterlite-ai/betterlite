#![cfg(test)]

use super::{BedrockChat, BedrockChatRequest, Call, Globals, compose, legacy, messages};
use crate::azure_dispatch::call::Composition;
use crate::bedrock_dispatch_contract::BedrockPlanRequest;
use crate::operation::{OperationError, OperationRequest};
use crate::prepared::deployment::Deployment;
use crate::provider::{Adapter as _, Provider};
use betterlite_bedrock::model_routes::{BedrockRoute, ParamValue};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeSet;
use std::sync::Arc;

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}
fn call(model: &str) -> Call {
    Call {
        plan: BedrockPlanRequest {
            model: model.to_owned(),
            ..BedrockPlanRequest::default()
        },
        ..Call::default()
    }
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
    for (model, want) in [
        ("invoke/foo", "invoke/foo"),
        ("converse_like/x/converse_like/y", "x/y"),
    ] {
        let out = compose(call(model), &Globals::default(), &catalog()).unwrap();
        assert_eq!(out.model, want);
        assert!(!out.shared_session);
        assert!(!out.explicit_config);
    }
}
fn runtime() {
    for (prefix, tag) in [
        ("openai", Tag::OpenAi),
        ("chat_completions", Tag::RuntimeChatCompletions),
    ] {
        let model = format!("{prefix}/openai.gpt-oss-20b");
        let out = compose(call(&model), &Globals::default(), &catalog()).unwrap();
        assert_eq!(out.tag, tag);
        assert_eq!(out.model, model);
    }
}
fn native() {
    for (model, expected) in [
        ("converse/claude", None),
        ("Claude", None),
        ("any-claude", Some("AmazonAnthropicClaudeMessagesConfig")),
        ("mantle/claude", Some("AmazonMantleMessagesConfig")),
        (
            "claude_platform/claude",
            Some("BedrockClaudePlatformMessagesConfig"),
        ),
    ] {
        assert_eq!(
            messages(model)
                .unwrap()
                .map(|config| config.tag.class_name()),
            expected
        );
    }
}
fn mantle() {
    let mut input = call("gpt");
    input.provider = BedrockChat::Mantle;
    let mut globals = Globals {
        api_base: Some("global".to_owned()),
        api_key: Some(SecretString::from("global")),
        ..Globals::default()
    };
    globals
        .headers
        .insert("x-test".to_owned(), "default".to_owned());
    globals
        .environment
        .insert("BEDROCK_MANTLE_API_BASE".to_owned(), "env".to_owned());
    let out = compose(input.clone(), &globals, &catalog()).unwrap();
    assert_eq!(out.api_base, globals.api_base);
    assert_eq!(out.headers, globals.headers);
    assert!(out.shared_session);
    assert_eq!(out.api_key.unwrap().expose_secret(), "global");
    input.plan.api_base = Some("explicit".to_owned());
    input
        .headers
        .insert("x-test".to_owned(), "caller".to_owned());
    let explicit = compose(input.clone(), &globals, &catalog()).unwrap();
    assert_eq!(explicit.api_base, input.plan.api_base);
    assert_eq!(explicit.headers, input.headers);
}
fn nova() {
    let mut input = call("nova");
    input.provider = BedrockChat::Nova;
    input
        .headers
        .insert("header".to_owned(), "caller".to_owned());
    let mut globals = Globals {
        api_key: Some(SecretString::from("global")),
        ..Globals::default()
    };
    globals
        .environment
        .insert("AMAZON_NOVA_API_KEY".to_owned(), "env".to_owned());
    let out = compose(input.clone(), &globals, &catalog()).unwrap();
    assert_eq!(
        out.api_base.as_deref(),
        Some("https://api.nova.amazon.com/v1")
    );
    assert_eq!(out.api_key.unwrap().expose_secret(), "env");
    assert!(out.headers.is_empty());
    globals.nova_key = Some(SecretString::from("nova"));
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
        compose(call("agent/test"), &globals, &catalog())
            .unwrap_err()
            .to_string(),
        "no Bedrock route is installed for 'agent'"
    );
    let out = compose(call("claude_platform/test"), &globals, &catalog()).unwrap();
    assert!(out.explicit_config && out.shared_session);
    assert_eq!(out.model, "test");
    assert_eq!(out.tag, Tag::ClaudePlatform);
}
fn unknown() {
    let out = compose(call("future.model"), &Globals::default(), &catalog()).unwrap();
    assert_eq!(out.route, BedrockRoute::Invoke);
    assert_eq!(out.tag, Tag::Invoke);
}
fn http() {
    execution::http_dispatch();
    for (slug, provider) in [
        ("bedrock", BedrockChat::Runtime),
        ("bedrock_mantle", BedrockChat::Mantle),
        ("amazon_nova", BedrockChat::Nova),
    ] {
        assert_eq!(
            Provider::from_slug(slug, &Arc::new(Composition::default())).unwrap(),
            Provider::BedrockChat(provider)
        );
    }
}
fn selector() {
    for (model, tag) in [
        ("amazon.titan", Tag::Titan),
        ("anthropic.claude-v2", Tag::Anthropic),
        ("anthropic.claude-3", Tag::AnthropicClaude),
        ("meta.foo", Tag::Llama),
        ("llama.foo", Tag::Llama),
        ("ai21.foo", Tag::Ai21),
        ("cohere.foo", Tag::Cohere),
        ("mistral.foo", Tag::Mistral),
        ("amazon.nova", Tag::Nova),
        ("qwen3.foo", Tag::Qwen3),
        ("qwen2.foo", Tag::Qwen2),
        ("twelvelabs.foo", Tag::TwelveLabs),
        ("mantle/foo", Tag::Mantle),
        ("converse_like/foo", Tag::Converse),
    ] {
        assert_eq!(
            compose(call(model), &Globals::default(), &catalog())
                .unwrap()
                .tag,
            tag,
            "{model}"
        );
    }
    for model in ["moonshot.foo", "deepseek_r1.foo"] {
        assert_eq!(
            compose(call(model), &Globals::default(), &catalog())
                .unwrap_err()
                .to_string(),
            "no Bedrock invoke config is installed for 'moonshot'"
        );
    }
}
fn boto() {
    let mut settings = AwsSettings {
        region_name: Some(String::new()),
        secret_access_key: Some(SecretString::from("old")),
        ..AwsSettings::default()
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
    let mut input = call("agent/test");
    input.api_key = Some(SecretString::from("private-secret"));
    let err = compose(input, &Globals::default(), &catalog()).unwrap_err();
    assert!(!format!("{err:?} {err}").contains("private-secret"));
    let mut client = Some(|| Err(legacy::ExtractionError));
    let failure = legacy::extract(&mut client, &mut AwsSettings::default()).unwrap_err();
    assert!(client.is_none());
    assert!(!format!("{failure:?}").contains("private-secret"));
}

mod execution;

mod bindings;
