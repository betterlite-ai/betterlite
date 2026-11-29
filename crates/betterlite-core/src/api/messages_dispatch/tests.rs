#![cfg(test)]

mod support;

use std::collections::BTreeMap;

use betterlite_anthropic::params::DEFAULT_MAX_TOKENS;
use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use rstest::rstest;
use secrecy::ExposeSecret;

use self::support::{Harness, Lookup, input, json, map, native_outcome, request, secret};
use super::error::MessagesDispatchError;
use super::project::{public_request, resolved_provider, route_context};
use super::records::{MESSAGES_ROUTE, MessagesDispatchInput, MessagesRouteContext};
use crate::api::messages_native_call::records::{BehaviorSettings, CallSettings};

const MAX_TOKENS_VARIABLE: &str = "DEFAULT_MAX_TOKENS";
const CONFIGURED_MAX_TOKENS: i64 = 2048;

#[derive(Clone, Copy)]
enum Scenario {
    FullProjection,
    UnboundCall,
    NoMaxTokens,
    AsyncWrapper,
    AsyncMarkerFalse,
    AsyncMarkerNotBool,
    ProviderFromResolution,
    CustomProviderFallback,
    ProviderUnknown,
    ProviderRefusal,
}

#[rstest]
#[case::full_projection(Scenario::FullProjection)]
#[case::unbound_call(Scenario::UnboundCall)]
#[case::no_max_tokens(Scenario::NoMaxTokens)]
#[case::async_wrapper(Scenario::AsyncWrapper)]
#[case::async_marker_false(Scenario::AsyncMarkerFalse)]
#[case::async_marker_not_a_bool(Scenario::AsyncMarkerNotBool)]
#[case::provider_from_resolution(Scenario::ProviderFromResolution)]
#[case::custom_provider_fallback(Scenario::CustomProviderFallback)]
#[case::provider_unknown(Scenario::ProviderUnknown)]
#[case::provider_refusal(Scenario::ProviderRefusal)]
#[tokio::test]
async fn messages_public_context(#[case] scenario: Scenario) {
    match scenario {
        Scenario::FullProjection => {
            let mut body = request("anthropic/claude-sonnet-4-5");
            body.max_tokens = Some(128);
            body.stream = true;
            body.api_base = Some("https://caller.example".to_owned());
            body.custom_llm_provider = Some("anthropic".to_owned());
            body.api_key = Some(secret("sk-test"));
            let forwarded = map(r#"{"user":"u-1","timeout":30}"#);
            let messages = body.messages.clone();
            let mut call = input(body);
            call.settings = CallSettings {
                default_max_tokens: 7,
                use_chat_completions_url: false,
                behavior: BehaviorSettings::default(),
            };
            call.forwarded = forwarded.clone();
            let harness = Harness::native("claude-sonnet-4-5", "anthropic");
            let result = harness.dispatch(&call).await.expect("the call dispatches");

            assert_eq!(result.request.model, "anthropic/claude-sonnet-4-5");
            assert_eq!(
                result.request.messages,
                vec![json(r#"{"role":"user","content":"hi"}"#)]
            );
            assert_eq!(
                result.request.max_tokens, 128,
                "the bound max_tokens wins over the settings default"
            );
            assert!(result.request.stream);
            assert_eq!(
                result.request.api_base.as_deref(),
                Some("https://caller.example")
            );
            assert_eq!(
                result.request.custom_llm_provider.as_deref(),
                Some("anthropic")
            );
            assert_eq!(
                result
                    .request
                    .api_key
                    .as_ref()
                    .map(ExposeSecret::expose_secret),
                Some("sk-test")
            );
            assert_eq!(result.request.kwargs, forwarded);
            assert_eq!(
                result.context,
                MessagesRouteContext {
                    route: MESSAGES_ROUTE,
                    provider: Some("anthropic".to_owned()),
                    model: "anthropic/claude-sonnet-4-5".to_owned(),
                }
            );
            assert_eq!(
                native_outcome(result.outcome),
                json(r#"{"id":"msg_native"}"#)
            );

            let lookups = harness.lookups();
            assert_eq!(
                lookups.len(),
                2,
                "the context resolves the provider before the executor does"
            );
            assert_eq!(
                lookups[0],
                Lookup {
                    model: Some("anthropic/claude-sonnet-4-5".to_owned()),
                    custom_llm_provider: Some("anthropic".to_owned()),
                    api_base: None,
                    api_key: None,
                },
                "the context resolves with the model and custom provider only"
            );
            assert_eq!(
                lookups[1].api_base.as_deref(),
                Some("https://caller.example")
            );
            assert_eq!(lookups[1].api_key.as_deref(), Some("sk-test"));

            let recorded = harness.calls();
            assert_eq!(recorded.len(), 1);
            assert_eq!(
                recorded[0].model, "claude-sonnet-4-5",
                "the executor runs the resolved model, the context keeps the requested one"
            );
            assert_eq!(
                recorded[0].messages, messages,
                "the executor runs the caller's messages"
            );
            assert_eq!(
                recorded[0].optional_request_params.get("max_tokens"),
                Some(&json("128")),
                "the executor runs the bound max_tokens, not the settings default"
            );
            assert_eq!(recorded[0].custom_llm_provider, "anthropic");
            assert_eq!(recorded[0].api_key.as_deref(), Some("sk-test"));
            assert!(recorded[0].stream);
            assert!(!recorded[0].is_async);
            assert_eq!(recorded[0].kwargs, forwarded);
        }
        Scenario::UnboundCall => {
            let call = MessagesDispatchInput {
                request: None,
                ..input(request("claude-sonnet-4-5"))
            };
            let harness = Harness::resolved("claude-sonnet-4-5", "anthropic");
            let error = harness
                .dispatch(&call)
                .await
                .err()
                .expect("a call bind() cannot satisfy is refused");
            assert!(matches!(error, MessagesDispatchError::NotProjected));
            assert_eq!(
                error.to_string(),
                "messages has no Python implementation, so every call must project to a native request"
            );
            assert!(harness.lookups().is_empty());
            assert!(harness.calls().is_empty());
        }
        Scenario::NoMaxTokens => {
            let mut body = request("claude-sonnet-4-5");
            body.max_tokens = None;
            let harness = Harness::native("claude-sonnet-4-5", "anthropic");
            let error = harness
                .dispatch(&input(body))
                .await
                .err()
                .expect("a call without an integer max_tokens is refused");
            assert!(matches!(error, MessagesDispatchError::NotProjected));
            assert_eq!(
                error.to_string(),
                "messages has no Python implementation, so every call must project to a native request"
            );
            assert!(
                harness.lookups().is_empty(),
                "a call that projects to nothing never resolves the provider"
            );
            assert!(harness.calls().is_empty());
        }
        Scenario::AsyncWrapper => {
            let mut call = input(request("claude-sonnet-4-5"));
            call.forwarded
                .insert("is_async".to_owned(), Json::Bool(true));
            let harness = Harness::native("claude-sonnet-4-5", "anthropic");
            let error = harness
                .dispatch(&call)
                .await
                .err()
                .expect("the async wrapper's inner call cannot be served");
            assert!(matches!(error, MessagesDispatchError::Bypassed));
            assert_eq!(
                error.to_string(),
                "messages has no Python implementation, so a call its bypass predicate matches cannot be served"
            );
            assert!(harness.lookups().is_empty());
            assert!(harness.calls().is_empty());
        }
        Scenario::AsyncMarkerFalse => {
            let mut call = input(request("claude-sonnet-4-5"));
            call.forwarded
                .insert("is_async".to_owned(), Json::Bool(false));
            let harness = Harness::native("claude-sonnet-4-5", "anthropic");
            let result = harness.dispatch(&call).await.expect("the call dispatches");
            assert_eq!(
                result.request.kwargs.get("is_async"),
                Some(&Json::Bool(false)),
                "the projection keeps the caller's kwargs as sent"
            );
            let recorded = harness.calls();
            assert_eq!(recorded.len(), 1);
            assert!(!recorded[0].is_async);
            assert!(
                !recorded[0].kwargs.contains_key("is_async"),
                "the executor pops the marker before the port runs"
            );
        }
        Scenario::AsyncMarkerNotBool => {
            let mut call = input(request("claude-sonnet-4-5"));
            call.forwarded
                .insert("is_async".to_owned(), Json::Text("true".to_owned()));
            let harness = Harness::native("claude-sonnet-4-5", "anthropic");
            let result = harness
                .dispatch(&call)
                .await
                .expect("only a literal true bypasses the call");
            assert_eq!(
                result.request.kwargs.get("is_async"),
                Some(&Json::Text("true".to_owned()))
            );
            let recorded = harness.calls();
            assert_eq!(recorded.len(), 1);
            assert!(!recorded[0].is_async);
            assert!(!recorded[0].kwargs.contains_key("is_async"));
        }
        Scenario::ProviderFromResolution => {
            let mut body = request("claude-sonnet-4-5");
            body.custom_llm_provider = Some("customvnd".to_owned());
            let call = input(body);
            let harness = Harness::resolved("claude-sonnet-4-5", "anthropic");
            let projected = public_request(&call).expect("the call projects");
            let context = route_context(
                &projected.model,
                resolved_provider(&projected, &harness.resolution),
            );
            assert_eq!(
                context.provider.as_deref(),
                Some("anthropic"),
                "get_llm_provider's answer wins over the custom provider"
            );
            assert_eq!(context.model, "claude-sonnet-4-5");
            assert_eq!(
                harness.lookups(),
                vec![Lookup {
                    model: Some("claude-sonnet-4-5".to_owned()),
                    custom_llm_provider: Some("customvnd".to_owned()),
                    api_base: None,
                    api_key: None,
                }]
            );
        }
        Scenario::CustomProviderFallback => {
            let mut body = request("unknownvnd/some-model");
            body.custom_llm_provider = Some("customvnd".to_owned());
            let call = input(body);
            let harness = Harness::refused();
            let projected = public_request(&call).expect("the call projects");
            let context = route_context(
                &projected.model,
                resolved_provider(&projected, &harness.resolution),
            );
            assert_eq!(
                context.provider.as_deref(),
                Some("customvnd"),
                "a refused lookup falls back to the custom provider"
            );
        }
        Scenario::ProviderUnknown => {
            let call = input(request("unknownvnd/some-model"));
            let harness = Harness::refused();
            let projected = public_request(&call).expect("the call projects");
            let context = route_context(
                &projected.model,
                resolved_provider(&projected, &harness.resolution),
            );
            assert_eq!(context.provider, None);
            assert_eq!(context.model, "unknownvnd/some-model");
        }
        Scenario::ProviderRefusal => {
            let harness = Harness::refused();
            let error = harness
                .dispatch(&input(request("unknownvnd/some-model")))
                .await
                .err()
                .expect("the executor cannot resolve a provider");
            assert!(matches!(error, MessagesDispatchError::Native(_)));
            assert!(
                harness.calls().is_empty(),
                "the port never runs without a provider"
            );
            assert_eq!(
                harness.lookups().len(),
                2,
                "the context is resolved before the executor refuses"
            );
        }
    }
}

enum ExpectedSettings {
    Tokens(i64),
    Rejected,
}

fn load(environment: &[(&str, &str)], source: &str) -> Result<Config, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }.load(source)
}

#[rstest]
#[case::unset_defaults(&[], ExpectedSettings::Tokens(DEFAULT_MAX_TOKENS))]
#[case::explicit_override(&[(MAX_TOKENS_VARIABLE, "2048")], ExpectedSettings::Tokens(CONFIGURED_MAX_TOKENS))]
#[case::empty_counts_as_unset(&[(MAX_TOKENS_VARIABLE, "")], ExpectedSettings::Tokens(DEFAULT_MAX_TOKENS))]
#[case::explicit_zero_is_used(&[(MAX_TOKENS_VARIABLE, "0")], ExpectedSettings::Tokens(0))]
#[case::not_a_number(&[(MAX_TOKENS_VARIABLE, "4k")], ExpectedSettings::Rejected)]
#[case::fraction_is_not_an_integer(&[(MAX_TOKENS_VARIABLE, "1.5")], ExpectedSettings::Rejected)]
fn loads_settings(#[case] environment: &[(&str, &str)], #[case] expected: ExpectedSettings) {
    let source = "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\n";
    let loaded = load(environment, source);
    let ExpectedSettings::Tokens(tokens) = expected else {
        let Err(error) = loaded else {
            panic!("a value that is not an integer fails the load")
        };
        assert!(error.to_string().contains(MAX_TOKENS_VARIABLE), "{error}");
        return;
    };
    let config = loaded.expect("the config loads");
    assert_eq!(config.litellm_settings.default_max_tokens, tokens);
    let settings = CallSettings {
        default_max_tokens: config.litellm_settings.default_max_tokens,
        use_chat_completions_url: config
            .sections
            .messages_native_call
            .use_chat_completions_url,
        behavior: BehaviorSettings::default(),
    };
    assert_eq!(
        settings.default_max_tokens, tokens,
        "the typed settings take the loaded value"
    );
    assert!(
        settings.use_chat_completions_url,
        "the selection key loads through the executor's own section"
    );
    assert_eq!(
        serde_json::from_str::<CallSettings>("{}")
            .expect("an absent setting takes its declared default")
            .default_max_tokens,
        DEFAULT_MAX_TOKENS
    );
}

#[test]
fn loads_settings_accepts_the_environment_variables_table() {
    let config = load(
        &[(MAX_TOKENS_VARIABLE, "1234")],
        "environment_variables:\n  DEFAULT_MAX_TOKENS: \"8192\"\n",
    )
    .expect("the variable is a known key");
    assert_eq!(config.environment_variables.len(), 1);
    assert_eq!(
        config.litellm_settings.default_max_tokens, 1234,
        "the injected environment map is what the loader reads"
    );
}

#[test]
fn loads_settings_keeps_unknown_keys_reported() {
    let error = load(
        &[],
        "litellm_settings:\n  messages_dispatch_vendor_flag: true\n",
    )
    .expect_err("the unknown key is reported");
    assert!(
        error.to_string().contains("messages_dispatch_vendor_flag"),
        "{error}"
    );
}
