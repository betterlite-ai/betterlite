#![cfg(test)]
#![allow(clippy::too_many_lines)]

mod support;

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::Number;

use self::support::{
    CacheReplacement, CallFlags, Credentials, FakeConfig, Harness, Target, call_input, chat, json,
    map, request, responses, target,
};
use super::error::{MessagesNativeCallError, NativeMessagesFailure};
use super::metadata::{AnthropicMetadata, MetadataError};
use super::records::{
    BehaviorSettings, CallSettings, DEFAULT_MAX_TOKENS, MessagesDispatch, MessagesNativeCallInput,
    MessagesNativeCallResult,
};
use super::selection::should_route_to_responses_api;
use crate::api::messages_native_execute::entry::MessagesEntryResult;
use crate::api::messages_options::error::MessagesOptionsError;
use crate::responses_bridge::ModelInfoError;

const DEFAULT_MAX_TOKENS_VARIABLE: &str = "DEFAULT_MAX_TOKENS";

fn request_json(model: &str) -> String {
    format!(
        r#"{{"model":"{model}","messages":[{{"role":"user","content":"hi"}}],"max_tokens":32}}"#
    )
}

fn input_from_json(request: &str, forwarded: &str) -> MessagesNativeCallInput {
    MessagesNativeCallInput {
        request: serde_json::from_str(request).expect("the request parses"),
        settings: CallSettings::default(),
        forwarded: serde_json::from_str(forwarded).expect("the forwarded kwargs parse"),
    }
}

fn object(value: &Json) -> &IndexMap<String, Json> {
    match value {
        Json::Object(fields) => fields,
        _other => panic!("the value is an object"),
    }
}

fn field<'value>(value: &'value Json, name: &str) -> &'value Json {
    object(value).get(name).expect("the field exists")
}

fn list(value: &Json) -> &[Json] {
    match value {
        Json::List(items) => items,
        _other => panic!("the value is a list"),
    }
}

fn text(value: &Json) -> &str {
    match value {
        Json::Text(text) => text,
        _other => panic!("the value is a string"),
    }
}

fn token_count(count: i64) -> Json {
    Json::Number(Number::from(count))
}

#[tokio::test]
async fn config_selection() {
    let body = r#"{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"hi"}],"max_tokens":32,"api_base":"https://caller.example"}"#;

    // A returned config takes the native path, with the resolved id, the caller's api_base and the config's own rule for the provider base
    let mut harness = Harness::default();
    harness.selector.config = Some(FakeConfig {
        uses_provider_api_base: true,
    });
    harness.resolution.target = Some(target(
        "claude-sonnet-4-5",
        "anthropic",
        Some("https://provider.internal"),
    ));
    match harness
        .run(&input_from_json(body, "{}"))
        .await
        .expect("the call runs")
    {
        MessagesNativeCallResult::Native(entry) => match *entry {
            MessagesEntryResult::Response(answer) => {
                assert_eq!(answer, json(r#"{"id":"msg_native"}"#));
            }
            _other => panic!("the port answers with a response"),
        },
        _other => panic!("a selected config runs natively"),
    }
    let recorded = harness.recorded();
    assert_eq!(
        recorded.target,
        Target::Provider {
            uses_provider_api_base: true
        }
    );
    assert_eq!(recorded.model, "claude-sonnet-4-5");
    assert_eq!(
        recorded.resolved_api_base.as_deref(),
        Some("https://provider.internal"),
        "a config that asks for the provider base receives it"
    );
    assert_eq!(
        harness
            .selector
            .asked
            .lock()
            .expect("the selector lock")
            .as_slice(),
        &[("anthropic".to_owned(), "claude-sonnet-4-5".to_owned())]
    );
    assert!(
        harness
            .bridges
            .asked
            .lock()
            .expect("the bridge lock")
            .is_empty()
    );

    // The provider config wins over a deployment that also opted into pass-through
    let mut harness = Harness::default();
    harness.selector.config = Some(FakeConfig {
        uses_provider_api_base: false,
    });
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let pass_through = r#"{"model_info":{"supported_endpoints":["/v1/messages"]}}"#;
    let _outcome = harness
        .run(&input_from_json(body, pass_through))
        .await
        .expect("the call runs");
    assert_eq!(
        harness.recorded().target,
        Target::Provider {
            uses_provider_api_base: false
        }
    );

    // No config and no pass-through opt-in: the bridges own the call
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let call = chat(
        harness
            .run(&input_from_json(&request_json("claude-sonnet-4-5"), "{}"))
            .await
            .expect("the call routes"),
    );
    assert_eq!(call.model, "claude-sonnet-4-5");
    assert_eq!(call.custom_llm_provider, "anthropic");
    assert!(harness.port.calls.lock().expect("the port lock").is_empty());
    assert!(
        harness
            .bridges
            .asked
            .lock()
            .expect("the bridge lock")
            .is_empty(),
        "equal requested and resolved ids never ask the bridge"
    );
}

#[derive(Clone, Copy)]
enum OptIn {
    Native { cache_control_ttl: bool },
    Routed,
}

#[rstest]
#[case::messages_listed(
    r#"{"supported_endpoints":["/v1/messages"]}"#,
    OptIn::Native {
        cache_control_ttl: false
    }
)]
#[case::messages_among_others(
    r#"{"supported_endpoints":["/v1/chat/completions","/v1/messages"]}"#,
    OptIn::Native {
        cache_control_ttl: false
    }
)]
#[case::messages_absent(r#"{"supported_endpoints":["/v1/chat/completions"]}"#, OptIn::Routed)]
#[case::endpoints_not_a_list(r#"{"supported_endpoints":"/v1/messages"}"#, OptIn::Routed)]
#[case::model_info_not_an_object(r#"["/v1/messages"]"#, OptIn::Routed)]
#[case::no_endpoints_key(r#"{}"#, OptIn::Routed)]
#[case::cache_control_ttl_true(
    r#"{"supported_endpoints":["/v1/messages"],"cache_control_ttl":true}"#,
    OptIn::Native {
        cache_control_ttl: true
    }
)]
#[case::cache_control_ttl_other(
    r#"{"supported_endpoints":["/v1/messages"],"cache_control_ttl":"true"}"#,
    OptIn::Native {
        cache_control_ttl: false
    }
)]
#[tokio::test]
async fn the_pass_through_opt_in_needs_the_messages_endpoint(
    #[case] model_info: &str,
    #[case] expected: OptIn,
) {
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "openai", None));
    let forwarded = format!(r#"{{"model_info":{model_info}}}"#);
    let outcome = harness
        .run(&input_from_json(
            &request_json("claude-sonnet-4-5"),
            &forwarded,
        ))
        .await
        .expect("the call runs");
    match expected {
        OptIn::Native { cache_control_ttl } => {
            match outcome {
                MessagesNativeCallResult::Native(_entry) => {}
                _other => panic!("the deployment passes through to its own endpoint"),
            }
            assert_eq!(
                harness.recorded().target,
                Target::OpenAiLike { cache_control_ttl }
            );
        }
        OptIn::Routed => {
            let call = chat(outcome);
            assert_eq!(call.model, "claude-sonnet-4-5");
            assert!(harness.port.calls.lock().expect("the port lock").is_empty());
        }
    }
}

#[tokio::test]
async fn a_registry_only_provider_is_never_selected() {
    for (provider, selected) in [
        ("crusoe", false),
        ("not-a-provider", false),
        ("anthropic", true),
    ] {
        let mut harness = Harness::default();
        harness.selector.config = Some(FakeConfig {
            uses_provider_api_base: false,
        });
        harness.resolution.target = Some(target("claude-sonnet-4-5", provider, None));
        let call = chat(
            harness
                .run(&input_from_json(&request_json("claude-sonnet-4-5"), "{}"))
                .await
                .expect("the call routes"),
        );
        assert_eq!(call.custom_llm_provider, provider);
        assert_eq!(
            harness
                .selector
                .asked
                .lock()
                .expect("the selector lock")
                .len(),
            usize::from(selected),
            "only a litellm.types.utils.LlmProviders member is asked for a config"
        );
    }
}

#[tokio::test]
async fn chat_bridge_selection() {
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    harness.bridges.modes =
        BTreeMap::from([(String::from("claude-sonnet-4-5"), String::from("chat"))]);
    let forwarded = r#"{"context_management":{"edits":[]},"is_async":true}"#;
    let call = chat(
        harness
            .run(&input_from_json(
                &request_json("claude-sonnet-4-5"),
                forwarded,
            ))
            .await
            .expect("the call routes"),
    );
    assert_eq!(call.model, "claude-sonnet-4-5");
    assert_eq!(call.custom_llm_provider, "anthropic");
    assert_eq!(call.max_tokens, 32);
    assert!(call.is_async);
    assert_eq!(
        call.kwargs.get("context_management"),
        Some(&json(r#"{"edits":[]}"#)),
        "the caller's extras reach the bridge"
    );
    assert_eq!(call.kwargs.get("is_async"), None);

    // A stripped id that still bridges to responses keeps the chat bridge
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("sonar", "perplexity", None));
    harness.bridges.modes = BTreeMap::from([
        (String::from("perplexity/sonar"), String::from("responses")),
        (String::from("sonar"), String::from("responses")),
    ]);
    let call = chat(
        harness
            .run(&input_from_json(&request_json("perplexity/sonar"), "{}"))
            .await
            .expect("the call routes"),
    );
    assert_eq!(
        call.model, "perplexity/sonar",
        "a bridge sees the model id as sent"
    );
    assert_eq!(
        harness
            .bridges
            .asked
            .lock()
            .expect("the bridge lock")
            .as_slice(),
        &[
            ("perplexity/sonar".to_owned(), "perplexity".to_owned()),
            ("sonar".to_owned(), "perplexity".to_owned()),
        ]
    );

    // A compaction request never reaches the responses bridge, even for openai
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("gpt-5.2", "openai", None));
    let call = chat(
        harness
            .run(&input_from_json(
                &request_json("gpt-5.2"),
                r#"{"compaction":{"type":"compact_20260112"}}"#,
            ))
            .await
            .expect("the call routes"),
    );
    assert_eq!(call.model, "gpt-5.2");
    assert!(
        harness
            .bridges
            .asked
            .lock()
            .expect("the bridge lock")
            .is_empty()
    );
}

#[tokio::test]
async fn responses_bridge_selection() {
    // openai always bridges to responses, without asking the bridge policy
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("gpt-5.2", "openai", None));
    let call = responses(
        harness
            .run(&input_from_json(&request_json("gpt-5.2"), "{}"))
            .await
            .expect("the call routes"),
    );
    assert_eq!(call.model, "gpt-5.2");
    assert_eq!(call.custom_llm_provider, "openai");
    assert!(
        harness
            .bridges
            .asked
            .lock()
            .expect("the bridge lock")
            .is_empty()
    );

    // A prefix the strip removes can lose the responses mode, and the original id keeps it
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("sonar-deep", "perplexity", None));
    harness.bridges.modes = BTreeMap::from([
        (
            String::from("perplexity/sonar-deep"),
            String::from("responses"),
        ),
        (String::from("sonar-deep"), String::from("chat")),
    ]);
    let call = responses(
        harness
            .run(&input_from_json(
                &request_json("perplexity/sonar-deep"),
                "{}",
            ))
            .await
            .expect("the call routes"),
    );
    assert_eq!(call.model, "perplexity/sonar-deep");
    assert_eq!(
        harness
            .bridges
            .asked
            .lock()
            .expect("the bridge lock")
            .as_slice(),
        &[
            ("perplexity/sonar-deep".to_owned(), "perplexity".to_owned()),
            ("sonar-deep".to_owned(), "perplexity".to_owned()),
        ]
    );

    // Equal ids cannot lose the mode, so the bridge is not consulted
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("sonar-deep", "perplexity", None));
    harness.bridges.modes =
        BTreeMap::from([(String::from("sonar-deep"), String::from("responses"))]);
    let call = chat(
        harness
            .run(&input_from_json(&request_json("sonar-deep"), "{}"))
            .await
            .expect("the call routes"),
    );
    assert_eq!(call.model, "sonar-deep");
    assert!(
        harness
            .bridges
            .asked
            .lock()
            .expect("the bridge lock")
            .is_empty()
    );

    // A stripped id that still bridges responses is not a lost mode
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("sonar", "perplexity", None));
    harness.bridges.modes = BTreeMap::from([
        (String::from("perplexity/sonar"), String::from("responses")),
        (String::from("sonar"), String::from("responses")),
    ]);
    let call = chat(
        harness
            .run(&input_from_json(&request_json("perplexity/sonar"), "{}"))
            .await
            .expect("the call routes"),
    );
    assert_eq!(call.model, "perplexity/sonar");

    // A deployment with no mode never routes to responses
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("sonar", "perplexity", None));
    let call = chat(
        harness
            .run(&input_from_json(&request_json("perplexity/sonar"), "{}"))
            .await
            .expect("the call routes"),
    );
    assert_eq!(call.model, "perplexity/sonar");

    // The configuration opts out of the responses path for every provider
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("gpt-5.2", "openai", None));
    let mut input = input_from_json(&request_json("gpt-5.2"), "{}");
    input.settings = CallSettings {
        use_chat_completions_url_for_anthropic_messages: true,
        ..CallSettings::default()
    };
    let call = chat(harness.run(&input).await.expect("the call routes"));
    assert_eq!(call.model, "gpt-5.2");

    // A bridge lookup failure surfaces before any bridge runs
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("sonar-deep", "perplexity", None));
    harness.bridges.fail_for = Some(String::from("perplexity/sonar-deep"));
    let error = harness
        .run(&input_from_json(
            &request_json("perplexity/sonar-deep"),
            "{}",
        ))
        .await
        .expect_err("the lookup fails the call");
    assert!(matches!(
        error,
        MessagesNativeCallError::Bridge(ModelInfoError::Unknown { .. })
    ));
}

#[tokio::test]
async fn an_unset_provider_never_routes_to_responses() {
    let harness = Harness::default();
    let bridge = &harness.bridges;
    let settings = CallSettings::default();
    assert!(
        !should_route_to_responses_api(&settings, None, Some("m"), Some("m"), bridge)
            .expect("the policy answers")
    );
    assert!(
        !should_route_to_responses_api(&settings, Some("anthropic"), None, Some("m"), bridge)
            .expect("the policy answers")
    );
    assert!(
        !should_route_to_responses_api(&settings, Some("anthropic"), Some("m"), None, bridge)
            .expect("the policy answers")
    );
    assert!(
        should_route_to_responses_api(&settings, Some("openai"), None, None, bridge)
            .expect("the policy answers")
    );
    let opted_out = CallSettings {
        use_chat_completions_url_for_anthropic_messages: true,
        ..CallSettings::default()
    };
    assert!(
        !should_route_to_responses_api(&opted_out, Some("openai"), None, None, bridge)
            .expect("the policy answers")
    );
}

#[derive(Clone, Copy)]
enum MetadataCase {
    Omitted,
    Rendered(Option<&'static str>),
    NotAnObject,
    WrongField,
}

#[rstest]
#[case::absent(None, MetadataCase::Omitted)]
#[case::null(Some("null"), MetadataCase::Omitted)]
#[case::empty_object(Some("{}"), MetadataCase::Rendered(None))]
#[case::user_id(Some(r#"{"user_id":"u-1"}"#), MetadataCase::Rendered(Some("u-1")))]
#[case::user_id_null(Some(r#"{"user_id":null}"#), MetadataCase::Rendered(None))]
#[case::other_keys_ignored(
    Some(r#"{"user_id":"u-1","litellm_metadata":{"team":"t"}}"#),
    MetadataCase::Rendered(Some("u-1"))
)]
#[case::user_id_number(Some(r#"{"user_id":4}"#), MetadataCase::WrongField)]
#[case::user_id_list(Some(r#"{"user_id":["u-1"]}"#), MetadataCase::WrongField)]
#[case::not_an_object(Some("[]"), MetadataCase::NotAnObject)]
#[case::text(Some(r#""user-1""#), MetadataCase::NotAnObject)]
#[tokio::test]
async fn metadata_validation(#[case] metadata: Option<&str>, #[case] expected: MetadataCase) {
    let mut body = request("claude-sonnet-4-5");
    body.metadata = metadata.map(json);
    match expected {
        MetadataCase::WrongField | MetadataCase::NotAnObject => {
            let mut harness = Harness::default();
            harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
            let error = harness
                .run(&call_input(body))
                .await
                .expect_err("the metadata is rejected");
            match expected {
                MetadataCase::WrongField => {
                    assert_eq!(
                        error.to_string(),
                        "the field metadata.user_id must be a string"
                    );
                    assert!(matches!(
                        error,
                        MessagesNativeCallError::Metadata(MetadataError::Field {
                            field: "user_id",
                            expected: "a string"
                        })
                    ));
                }
                _other => {
                    assert_eq!(error.to_string(), "the field metadata must be an object");
                    assert!(matches!(
                        error,
                        MessagesNativeCallError::Metadata(MetadataError::NotAnObject)
                    ));
                }
            }
            assert!(
                harness.port.calls.lock().expect("the port lock").is_empty(),
                "no transport runs on a bad metadata"
            );
            assert!(
                harness
                    .bridges
                    .asked
                    .lock()
                    .expect("the bridge lock")
                    .is_empty()
            );
            assert!(
                harness
                    .resolution
                    .lookups
                    .lock()
                    .expect("the lookup lock")
                    .is_empty(),
                "metadata is validated before the provider is resolved"
            );
        }
        MetadataCase::Omitted | MetadataCase::Rendered(_) => {
            let expected_record = match expected {
                MetadataCase::Rendered(user_id) => Some(AnthropicMetadata {
                    user_id: user_id.map(str::to_owned),
                }),
                _other => None,
            };

            let mut native = Harness::default();
            native.selector.config = Some(FakeConfig {
                uses_provider_api_base: false,
            });
            native.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
            let _outcome = native
                .run(&call_input(body.clone()))
                .await
                .expect("the native call runs");
            let optional = native.recorded().optional;
            match &expected_record {
                Some(record) => assert_eq!(
                    optional.get("metadata"),
                    Some(&record.to_json()),
                    "the validated metadata is sent without its absent fields"
                ),
                None => assert_eq!(
                    optional.get("metadata"),
                    None,
                    "an absent or null metadata is not sent"
                ),
            }

            // The forward call carries the typed record for the bridges to send
            let mut harness = Harness::default();
            harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
            let call = chat(
                harness
                    .run(&call_input(body))
                    .await
                    .expect("the call routes"),
            );
            assert_eq!(call.metadata, expected_record);
        }
    }
}

#[rstest]
#[case::unset(&[], Some(DEFAULT_MAX_TOKENS))]
#[case::explicit(&[(DEFAULT_MAX_TOKENS_VARIABLE, "8192")], Some(8192))]
#[case::empty_counts_as_unset(&[(DEFAULT_MAX_TOKENS_VARIABLE, "")], Some(DEFAULT_MAX_TOKENS))]
#[case::invalid(&[(DEFAULT_MAX_TOKENS_VARIABLE, "4k")], None)]
#[tokio::test]
async fn loads_settings(#[case] environment: &[(&str, &str)], #[case] expected: Option<i64>) {
    let source = "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\n";
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let loaded = ConfigLoader { lookup }.load(source);
    let Some(tokens) = expected else {
        let error = loaded.expect_err("a value that is not a number fails the load");
        assert!(
            error.to_string().contains(DEFAULT_MAX_TOKENS_VARIABLE),
            "{error}"
        );
        return;
    };
    let config = loaded.expect("the config loads");
    assert_eq!(config.litellm_settings.default_max_tokens, tokens);
    assert!(
        config
            .sections
            .messages_native_call
            .use_chat_completions_url_for_anthropic_messages
    );
    let declared: CallSettings =
        serde_json::from_str("{}").expect("an absent setting takes its declared default");
    assert_eq!(declared.default_max_tokens, 4096);
    assert_eq!(declared.default_max_tokens, DEFAULT_MAX_TOKENS);
    assert_eq!(
        CallSettings::default().default_max_tokens,
        DEFAULT_MAX_TOKENS
    );
    assert!(!declared.use_chat_completions_url_for_anthropic_messages);

    let settings = CallSettings {
        default_max_tokens: config.litellm_settings.default_max_tokens,
        use_chat_completions_url_for_anthropic_messages: config
            .sections
            .messages_native_call
            .use_chat_completions_url_for_anthropic_messages,
        behavior: BehaviorSettings::default(),
    };

    // The loaded selection sends an OpenAI request to chat/completions
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("gpt-5.2", "openai", None));
    let mut input = call_input(request("gpt-5.2"));
    input.settings = settings;
    let call = chat(harness.run(&input).await.expect("the call routes"));
    assert_eq!(call.model, "gpt-5.2");

    // The loaded default fills an absent max_tokens, and an explicit one wins
    let mut absent_native = Harness::default();
    absent_native.selector.config = Some(FakeConfig {
        uses_provider_api_base: false,
    });
    absent_native.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let mut absent = request("claude-sonnet-4-5");
    absent.max_tokens = None;
    let mut input = call_input(absent);
    input.settings = settings;
    let _outcome = absent_native
        .run(&input)
        .await
        .expect("the native call runs");
    assert_eq!(
        absent_native.recorded().optional.get("max_tokens"),
        Some(&token_count(tokens))
    );

    let mut explicit_native = Harness::default();
    explicit_native.selector.config = Some(FakeConfig {
        uses_provider_api_base: false,
    });
    explicit_native.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let mut input = call_input(request("claude-sonnet-4-5"));
    input.settings = settings;
    let _outcome = explicit_native
        .run(&input)
        .await
        .expect("the native call runs");
    assert_eq!(
        explicit_native.recorded().optional.get("max_tokens"),
        Some(&token_count(32))
    );
}

#[tokio::test]
async fn a_mock_response_short_circuits_before_any_branch() {
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    harness.selector.config = Some(FakeConfig {
        uses_provider_api_base: false,
    });
    harness.mcp.expands = true;
    let mut body = request("claude-sonnet-4-5");
    body.tools = Some(vec![json(
        r#"{"type":"web_search_20250305","name":"web_search"}"#,
    )]);
    let mut input = call_input(body);
    input.forwarded = map(r#"{"mock_response":"hello"}"#);
    match harness.run(&input).await.expect("the mock answers") {
        MessagesNativeCallResult::Mock(message) => {
            assert_eq!(message.content.first().expect("one block").text, "hello");
            assert_eq!(message.id, "msg_013Zva2CMHLNnXjNJJKqJ2EF");
            assert_eq!(message.model, "claude-sonnet-4-20250514");
        }
        _other => panic!("the mock answers before MCP or any config selection"),
    }
    assert!(harness.port.calls.lock().expect("the port lock").is_empty());
    assert!(
        harness
            .selector
            .asked
            .lock()
            .expect("the selector lock")
            .is_empty()
    );
    assert_eq!(
        harness
            .resolution
            .lookups
            .lock()
            .expect("the lookup lock")
            .len(),
        1,
        "the provider is resolved before the mock answers"
    );
}

#[tokio::test]
async fn an_empty_or_non_string_mock_response_does_not_mock() {
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    harness.mcp.expands = true;
    let mut body = request("claude-sonnet-4-5");
    body.tools = Some(vec![json(
        r#"{"type":"web_search_20250305","name":"web_search"}"#,
    )]);
    body.container = Some(json(r#"{"skills":[]}"#));
    let mut input = call_input(body);
    input.forwarded = map(r#"{"mock_response":"","is_async":true}"#);
    match harness.run(&input).await.expect("the call routes") {
        MessagesDispatch::Mcp(expansion) => {
            assert_eq!(expansion.call.model, "claude-sonnet-4-5");
            assert_eq!(expansion.container, Some(json(r#"{"skills":[]}"#)));
            assert!(expansion.call.is_async);
            assert_eq!(
                expansion.call.kwargs.get("mock_response"),
                Some(&Json::Text(String::new())),
                "an empty mock_response is not a mock and stays a caller extra"
            );
        }
        _other => panic!("an empty mock_response leaves the MCP expansion in charge"),
    }

    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let mut input = call_input(request("claude-sonnet-4-5"));
    input.forwarded = map(r#"{"mock_response":7}"#);
    let call = chat(harness.run(&input).await.expect("the call routes"));
    assert_eq!(call.model, "claude-sonnet-4-5");

    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let mut input = call_input(request("claude-sonnet-4-5"));
    input.forwarded = map(r#"{"mock_response":"litellm.RateLimitError"}"#);
    let error = harness
        .run(&input)
        .await
        .expect_err("the mock error fails the call");
    assert!(matches!(
        error,
        MessagesNativeCallError::Options(MessagesOptionsError::MockRateLimit { .. })
    ));
}

#[tokio::test]
async fn mcp_expansion_runs_before_config_selection() {
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    harness.selector.config = Some(FakeConfig {
        uses_provider_api_base: false,
    });
    harness.mcp.expands = true;
    let mut body = request("anthropic/claude-sonnet-4-5");
    body.tools = Some(vec![json(
        r#"{"type":"web_search_20250305","name":"web_search"}"#,
    )]);
    body.container = Some(json(r#"{"skills":[]}"#));
    let mut input = call_input(body);
    input.forwarded = map(r#"{"is_async":true}"#);
    match harness.run(&input).await.expect("the call expands") {
        MessagesNativeCallResult::Mcp(expansion) => {
            assert_eq!(
                expansion.call.model, "claude-sonnet-4-5",
                "the MCP loop receives the resolved id"
            );
            assert_eq!(expansion.container, Some(json(r#"{"skills":[]}"#)));
            assert!(expansion.call.is_async);
        }
        _other => panic!("tools with a gateway reference expand first"),
    }
    assert!(
        harness
            .selector
            .asked
            .lock()
            .expect("the selector lock")
            .is_empty()
    );
    assert!(
        harness
            .bridges
            .asked
            .lock()
            .expect("the bridge lock")
            .is_empty()
    );
    assert!(harness.port.calls.lock().expect("the port lock").is_empty());
}

#[tokio::test]
async fn the_mcp_handler_is_skipped_when_asked_or_unneeded() {
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    harness.mcp.expands = true;
    let mut body = request("claude-sonnet-4-5");
    body.tools = Some(vec![json(
        r#"{"type":"web_search_20250305","name":"web_search"}"#,
    )]);
    let mut input = call_input(body);
    input.forwarded = map(r#"{"_skip_mcp_handler":true}"#);
    let call = chat(harness.run(&input).await.expect("the call routes"));
    assert_eq!(call.kwargs.get("_skip_mcp_handler"), None);

    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    harness.mcp.expands = true;
    let call = chat(
        harness
            .run(&input_from_json(&request_json("claude-sonnet-4-5"), "{}"))
            .await
            .expect("the call routes"),
    );
    assert_eq!(call.model, "claude-sonnet-4-5");

    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let mut body = request("claude-sonnet-4-5");
    body.tools = Some(vec![json(
        r#"{"type":"web_search_20250305","name":"web_search"}"#,
    )]);
    let call = chat(
        harness
            .run(&call_input(body))
            .await
            .expect("the call routes"),
    );
    assert_eq!(call.model, "claude-sonnet-4-5");
}

#[tokio::test]
async fn sanitizing_runs_unless_the_caller_presanitized() {
    let Json::List(original) = json(
        r#"[
            {"role":"user","content":[{"type":"text","text":"  "},{"type":"text","text":"hi"}]},
            {"role":"assistant","content":[{"type":"tool_use","id":"tool.u/1","name":"search","input":{}}]},
            {"role":"user","content":[
                {"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{"query":"rust"}},
                {"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[{"type":"web_search_result","url":"https://example.com","title":"Example","snippet":"Snippet"}]}
            ]}
        ]"#,
    ) else {
        panic!("the fixture is a list");
    };

    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let mut body = request("claude-sonnet-4-5");
    body.messages = original.clone();
    body.presanitized = false;
    let call = chat(
        harness
            .run(&call_input(body))
            .await
            .expect("the call routes"),
    );
    let sanitized = call.messages;
    assert_eq!(sanitized.len(), 3);
    let first = list(field(
        sanitized.first().expect("the first message"),
        "content",
    ));
    assert_eq!(first.len(), 1, "the empty text block is dropped");
    assert_eq!(text(field(first.first().expect("one block"), "text")), "hi");
    let assistant = list(field(
        sanitized.get(1).expect("the second message"),
        "content",
    ));
    assert_eq!(
        text(field(assistant.first().expect("one block"), "id")),
        "tool_u_1"
    );
    let third = list(field(
        sanitized.get(2).expect("the third message"),
        "content",
    ));
    assert_eq!(third.len(), 1, "the replayed search blocks flatten");
    assert!(
        text(field(third.first().expect("one block"), "text"))
            .starts_with("Web search results for 'rust':")
    );

    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let mut body = request("claude-sonnet-4-5");
    body.messages = original.clone();
    body.presanitized = true;
    let call = chat(
        harness
            .run(&call_input(body))
            .await
            .expect("the call routes"),
    );
    assert_eq!(call.messages, original);

    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let mut body = request("claude-sonnet-4-5");
    body.messages = original.clone();
    body.presanitized = false;
    let mut input = call_input(body);
    input.forwarded = map(r#"{"_litellm_messages_presanitized":true}"#);
    let call = chat(harness.run(&input).await.expect("the call routes"));
    assert_eq!(call.messages, original);
    assert_eq!(
        call.kwargs.get("_litellm_messages_presanitized"),
        None,
        "the control key never reaches a provider or a bridge"
    );
}

#[tokio::test]
async fn the_cache_hook_sees_the_request_and_its_answer_is_used() {
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    harness.hook.replacement = Some(CacheReplacement {
        messages: Some(vec![json(r#"{"role":"user","content":"rewritten"}"#)]),
        system: Some(json(r#""replaced system""#)),
    });
    let mut body = request("claude-sonnet-4-5");
    body.system = Some(json(r#""caller system""#));
    body.tools = Some(vec![json(r#"{"name":"lookup","input_schema":{}}"#)]);
    body.api_base = Some(String::from("https://caller.example"));
    body.custom_llm_provider = Some(String::from("anthropic"));
    let mut input = call_input(body);
    input.forwarded =
        map(r#"{"is_async":true,"_skip_mcp_handler":true,"cache_control_injection_points":[]}"#);
    let call = chat(harness.run(&input).await.expect("the call routes"));
    let seen = harness
        .hook
        .requests
        .lock()
        .expect("the hook lock")
        .first()
        .expect("the hook ran")
        .clone();
    assert_eq!(seen.model, "claude-sonnet-4-5");
    assert_eq!(seen.custom_llm_provider.as_deref(), Some("anthropic"));
    assert_eq!(seen.api_base.as_deref(), Some("https://caller.example"));
    assert_eq!(
        seen.tools,
        Some(vec![json(r#"{"name":"lookup","input_schema":{}}"#)])
    );
    assert_eq!(
        seen.kwargs.get("is_async"),
        Some(&Json::Bool(true)),
        "the internal flags are popped after the hook, not before it"
    );
    assert_eq!(
        call.messages,
        vec![json(r#"{"role":"user","content":"rewritten"}"#)]
    );
    assert_eq!(call.system, Some(json(r#""replaced system""#)));
    assert_eq!(call.kwargs.get("is_async"), None);
    assert_eq!(call.kwargs.get("_skip_mcp_handler"), None);
    assert_eq!(
        call.kwargs.get("cache_control_injection_points"),
        Some(&json("[]"))
    );
}

#[tokio::test]
async fn the_native_call_forms_the_anthropic_parameters() {
    let mut harness = Harness::default();
    harness.selector.config = Some(FakeConfig {
        uses_provider_api_base: false,
    });
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let tool = json(r#"{"name":"lookup","input_schema":{"type":"object"}}"#);
    let mut body = request("claude-sonnet-4-5");
    body.messages = vec![json(
        r#"{"role":"user","content":[{"type":"text","text":"hi","provider_specific_fields":{"origin":"litellm"}}]}"#,
    )];
    body.metadata = Some(json(r#"{"user_id":"u-1"}"#));
    body.stop_sequences = Some(vec![String::from("END")]);
    body.system = Some(json(r#""be brief""#));
    body.temperature = Some(0.2);
    body.thinking = Some(json(r#"{"type":"enabled","budget_tokens":1024}"#));
    body.tool_choice = Some(json(r#"{"type":"auto"}"#));
    body.tools = Some(vec![tool.clone()]);
    body.top_k = Some(5);
    body.top_p = Some(0.9);
    body.container = Some(json(r#"{"skills":[]}"#));
    body.stream = true;
    let mut input = call_input(body);
    input.forwarded = map(
        r#"{"context_management":{"edits":[]},"drop_params":true,"is_async":true,"_skip_mcp_handler":true}"#,
    );
    let _outcome = harness.run(&input).await.expect("the native call runs");
    let recorded = harness.recorded();
    assert_eq!(
        recorded.flags,
        CallFlags {
            stream: true,
            is_async: true
        }
    );
    assert_eq!(
        recorded.credentials,
        Credentials {
            api_key: false,
            client: false
        }
    );
    assert_eq!(recorded.kwargs.get("is_async"), None);
    assert_eq!(recorded.kwargs.get("_skip_mcp_handler"), None);
    assert_eq!(
        recorded.kwargs.get("drop_params"),
        Some(&Json::Bool(true)),
        "the caller's extras still reach the base handler's kwargs"
    );
    let optional = recorded.optional;
    assert_eq!(optional.get("max_tokens"), Some(&token_count(32)));
    assert_eq!(
        optional.get("metadata"),
        Some(&json(r#"{"user_id":"u-1"}"#))
    );
    assert_eq!(optional.get("stop_sequences"), Some(&json(r#"["END"]"#)));
    assert_eq!(optional.get("system"), Some(&json(r#""be brief""#)));
    assert_eq!(optional.get("temperature"), Some(&json("0.2")));
    assert_eq!(
        optional.get("thinking"),
        Some(&json(r#"{"type":"enabled","budget_tokens":1024}"#))
    );
    assert_eq!(
        optional.get("tool_choice"),
        Some(&json(r#"{"type":"auto"}"#))
    );
    assert_eq!(optional.get("tools"), Some(&Json::List(vec![tool])));
    assert_eq!(optional.get("top_k"), Some(&token_count(5)));
    assert_eq!(optional.get("top_p"), Some(&json("0.9")));
    assert_eq!(optional.get("container"), Some(&json(r#"{"skills":[]}"#)));
    assert_eq!(
        optional.get("context_management"),
        Some(&json(r#"{"edits":[]}"#))
    );
    assert_eq!(optional.get("stream"), Some(&Json::Bool(true)));
    assert_eq!(optional.get("is_async"), None);
    assert_eq!(optional.get("drop_params"), None);
    let message = recorded.messages.first().expect("the native message");
    let block = list(field(message, "content"))
        .first()
        .expect("the text block");
    assert!(
        !object(block).contains_key("provider_specific_fields"),
        "LiteLLM's own block keys are stripped before the provider call"
    );
    assert_eq!(text(field(block, "text")), "hi");
}

#[rstest]
#[case::enabled_rewrites(
    true,
    Some(r#"{"type":"enabled","budget_tokens":1024}"#),
    Some(r#"{"type":"enabled","budget_tokens":1024,"display":"summarized"}"#)
)]
#[case::disabled_left_alone(true, Some(r#"{"type":"disabled"}"#), Some(r#"{"type":"disabled"}"#))]
#[case::setting_off(false, Some(r#"{"type":"enabled"}"#), Some(r#"{"type":"enabled"}"#))]
#[case::absent(true, None, None)]
#[case::not_an_object(true, Some(r#""enabled""#), Some(r#""enabled""#))]
#[tokio::test]
async fn auto_summary_rewrites_only_live_thinking(
    #[case] enabled: bool,
    #[case] thinking: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let mut harness = Harness::default();
    harness.selector.config = Some(FakeConfig {
        uses_provider_api_base: false,
    });
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let mut body = request("claude-sonnet-4-5");
    body.thinking = thinking.map(json);
    let mut input = call_input(body);
    input.settings = CallSettings {
        behavior: BehaviorSettings {
            reasoning_auto_summary: enabled,
            drop_params: false,
        },
        ..CallSettings::default()
    };
    let _outcome = harness.run(&input).await.expect("the native call runs");
    let optional = harness.recorded().optional;
    match expected {
        Some(raw) => assert_eq!(optional.get("thinking"), Some(&json(raw))),
        None => assert_eq!(optional.get("thinking"), None),
    }
}

#[rstest]
#[case::config_asks(
    Some(true),
    Some("caller.example"),
    Some("provider.internal"),
    Some("provider.internal")
)]
#[case::config_declines(
    Some(false),
    Some("caller.example"),
    Some("provider.internal"),
    Some("caller.example")
)]
#[case::openai_like_never_uses_it(
    None,
    Some("caller.example"),
    Some("provider.internal"),
    Some("caller.example")
)]
#[case::provider_base_without_a_caller_base(
    Some(true),
    None,
    Some("provider.internal"),
    Some("provider.internal")
)]
#[case::no_provider_base(Some(true), Some("caller.example"), None, Some("caller.example"))]
#[case::no_bases_at_all(Some(false), None, None, None)]
#[tokio::test]
async fn the_provider_base_wins_only_for_a_config_that_asks(
    #[case] uses_provider_api_base: Option<bool>,
    #[case] caller_base: Option<&str>,
    #[case] provider_base: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", provider_base));
    let forwarded = match uses_provider_api_base {
        Some(uses) => {
            harness.selector.config = Some(FakeConfig {
                uses_provider_api_base: uses,
            });
            IndexMap::new()
        }
        None => map(r#"{"model_info":{"supported_endpoints":["/v1/messages"]}}"#),
    };
    let mut body = request("claude-sonnet-4-5");
    body.api_base = caller_base.map(str::to_owned);
    let mut input = call_input(body);
    input.forwarded = forwarded;
    let _outcome = harness.run(&input).await.expect("the native call runs");
    assert_eq!(harness.recorded().resolved_api_base.as_deref(), expected);
}

#[tokio::test]
async fn a_native_failure_is_returned_as_the_provider_error() {
    let failure = NativeMessagesFailure {
        class: String::from("RateLimitError"),
        message: String::from("slow down"),
        status: Some(429),
        kind: None,
        param: None,
        code: None,
    };
    let mut harness = Harness::default();
    harness.selector.config = Some(FakeConfig {
        uses_provider_api_base: false,
    });
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    harness.port.failure = Some(failure.clone());
    let error = harness
        .run(&call_input(request("claude-sonnet-4-5")))
        .await
        .expect_err("the provider failure surfaces");
    assert_eq!(error.to_string(), "slow down");
    match &error {
        MessagesNativeCallError::Native(seen) => assert_eq!(seen, &failure),
        _other => panic!("the native failure keeps the provider's own fields"),
    }
}
