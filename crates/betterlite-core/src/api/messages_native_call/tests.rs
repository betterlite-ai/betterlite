#![cfg(test)]

mod calls;
mod routing;
mod support;

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::Number;

use self::support::{FakeConfig, Harness, Target, call_input, chat, json, request, target};
use super::error::MessagesNativeCallError;
use super::metadata::{AnthropicMetadata, MetadataError};
use super::records::{
    BehaviorSettings, CallSettings, DEFAULT_MAX_TOKENS, MessagesNativeCallInput,
    MessagesNativeCallResult,
};
use crate::api::messages_native_execute::entry::MessagesEntryResult;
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
    let Json::Object(fields) = value else {
        panic!("the value is an object")
    };
    fields
}

fn field<'value>(value: &'value Json, name: &str) -> &'value Json {
    object(value).get(name).expect("the field exists")
}

fn list(value: &Json) -> &[Json] {
    let Json::List(items) = value else {
        panic!("the value is a list")
    };
    items
}

fn text(value: &Json) -> &str {
    let Json::Text(content) = value else {
        panic!("the value is a string")
    };
    content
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
    let outcome = harness
        .run(&input_from_json(body, "{}"))
        .await
        .expect("the call runs");
    let MessagesNativeCallResult::Native(entry) = outcome else {
        panic!("a selected config runs natively")
    };
    let MessagesEntryResult::Response(answer) = *entry else {
        panic!("the port answers with a response")
    };
    assert_eq!(answer, json(r#"{"id":"msg_native"}"#));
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
    let outcome = harness
        .run(&input_from_json(&request_json("gpt-5.2"), "{}"))
        .await
        .expect("the call routes");
    let MessagesNativeCallResult::Responses(call) = outcome else {
        panic!("the call routes to responses")
    };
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
    let outcome = harness
        .run(&input_from_json(
            &request_json("perplexity/sonar-deep"),
            "{}",
        ))
        .await
        .expect("the call routes");
    let MessagesNativeCallResult::Responses(call) = outcome else {
        panic!("the call routes to responses")
    };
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
                MetadataCase::Omitted | MetadataCase::Rendered(_) | MetadataCase::NotAnObject => {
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
                MetadataCase::Omitted | MetadataCase::WrongField | MetadataCase::NotAnObject => {
                    None
                }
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
