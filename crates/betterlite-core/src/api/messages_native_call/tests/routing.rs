use betterlite_anthropic::params::DEFAULT_MAX_TOKENS;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use super::super::records::{BehaviorSettings, CallSettings, MessagesNativeCallResult};
use super::super::selection::should_route_to_responses_api;
use super::support::{FakeConfig, Harness, Target, call_input, chat, map, request, target};
use super::{input_from_json, request_json};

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
#[case::no_endpoints_key("{}", OptIn::Routed)]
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
            assert!(
                matches!(outcome, MessagesNativeCallResult::Native(_)),
                "the deployment passes through to its own endpoint"
            );
            assert_eq!(
                harness.recorded().target,
                Target::OpenAiLike { cache_control_ttl }
            );
        }
        OptIn::Routed => {
            let MessagesNativeCallResult::Responses(call) = outcome else {
                panic!("an unlisted endpoint routes openai to the responses bridge")
            };
            assert_eq!(call.model, "claude-sonnet-4-5");
            assert!(harness.port.calls.lock().expect("the port lock").is_empty());
        }
    }
}

#[rstest]
#[case::registry_only_provider("crusoe", false)]
#[case::unknown_provider("not-a-provider", false)]
#[case::litellm_provider("anthropic", true)]
#[tokio::test]
async fn a_registry_only_provider_is_never_selected(
    #[case] provider: &str,
    #[case] selected: bool,
) {
    let mut harness = Harness::default();
    harness.selector.config = Some(FakeConfig {
        uses_provider_api_base: false,
    });
    harness.resolution.target = Some(target("claude-sonnet-4-5", provider, None));
    let outcome = harness
        .run(&input_from_json(&request_json("claude-sonnet-4-5"), "{}"))
        .await
        .expect("the call routes");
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
    if selected {
        let MessagesNativeCallResult::Native(_) = outcome else {
            panic!("a known provider runs the selected config natively")
        };
        assert_eq!(
            harness.recorded().target,
            Target::Provider {
                uses_provider_api_base: false
            }
        );
    } else {
        let call = chat(outcome);
        assert_eq!(call.custom_llm_provider, provider);
    }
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
        default_max_tokens: DEFAULT_MAX_TOKENS,
        use_chat_completions_url: true,
        behavior: BehaviorSettings::default(),
    };
    assert!(
        !should_route_to_responses_api(&opted_out, Some("openai"), None, None, bridge)
            .expect("the policy answers")
    );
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
async fn an_explicit_null_compaction_still_routes_to_responses() {
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("gpt-5.2", "openai", None));
    let outcome = harness
        .run(&input_from_json(
            &request_json("gpt-5.2"),
            r#"{"compaction":null}"#,
        ))
        .await
        .expect("the call routes");
    let MessagesNativeCallResult::Responses(call) = outcome else {
        panic!("the call routes to responses")
    };
    assert_eq!(call.model, "gpt-5.2");
    assert_eq!(
        call.kwargs.get("compaction"),
        Some(&Json::Null),
        "an explicit null compaction stays a caller extra"
    );
}
