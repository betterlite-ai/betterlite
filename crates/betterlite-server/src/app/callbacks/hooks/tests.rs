#![cfg(test)]

mod batch_redis;

use std::collections::BTreeMap;
use std::future::ready;
use std::ptr::addr_eq;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::callback_logger::resolver::LoggerResolver as _;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::sqs_logging::health::HEALTH_CHECK_PAYLOAD;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::dynamic_limits::ports::{DynamicLimitRouter, RouterReadError};
use betterlite_rate_limit::provider_attribution::ModelGroupLimits;
use indexmap::IndexMap;
use rstest::rstest;

use super::names::HookName;
use super::rate_limit::legacy;
use super::{HookBuild, HookError, NamedHook, booted, configured, hook_for};
use crate::app::callbacks::start;
use crate::app::inference::chat_stream::ProxySlotRelease;
use crate::app::tests::started_state;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{FailureReply, PreCallReturn, ProxyCallback as _};
use crate::proxy_logging::state::callbacks::{callbacks, get_proxy_hook};
use crate::proxy_logging::testing::stub_callback;
use crate::routes::tests::{empty_config, state_for, state_in};
use crate::state::sdk_callbacks::names::InterceptionName;
use crate::state::sdk_callbacks::tests::entry;
use crate::state::{ServerState, logging_wiring};
use crate::stream_cleanup::ports::SlotRelease as _;

fn state_with(source: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    state_for(&config)
}

async fn configured_hooks(state: &Arc<ServerState>) -> Result<Vec<NamedHook>, HookError> {
    booted(state).await
}

// every hook builds as a stub named after it, and each build is recorded with its args as JSON
async fn stub_hooks(source: &str) -> (Vec<NamedHook>, Vec<(HookName, String)>) {
    let state = state_with(source);
    let mut builds = Vec::new();
    let hooks = configured(&state.config, &mut |name, args| {
        builds.push((name, serde_json::to_string(&args).unwrap()));
        let stub: HookBuild = Ok(Some(stub_callback(<&str>::from(name))));
        Box::pin(ready(stub))
    })
    .await
    .unwrap();
    (hooks, builds)
}

#[tokio::test]
async fn the_vector_store_hook_still_stops_startup_naming_it() {
    let state = state_with(
        "litellm_settings:\n  callbacks: [prometheus, vector_store_pre_call_hook, dynamic_rate_limiter]\n",
    );
    let Err(HookError::Registry(RegistryError::UnavailableAdapter { name })) =
        configured_hooks(&state).await
    else {
        panic!("the hook name has no built arm");
    };
    assert_eq!(name, "vector_store_pre_call_hook");
}

#[rstest]
#[case::no_callbacks("")]
#[case::logger_names_only("litellm_settings:\n  callbacks: [pagerduty]\n")]
#[case::hook_name_in_success_callback(
    "litellm_settings:\n  success_callback: [dynamic_rate_limiter]\n"
)]
#[tokio::test]
async fn callbacks_without_hook_names_give_no_hooks(#[case] source: &str) {
    assert!(
        configured_hooks(&state_with(source))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn sdk_interceptions_skip_hooks() {
    let state = state_with(
        "litellm_settings:\n  callbacks: [compression_interception, code_interpreter_interception, websearch_interception]\n",
    );
    assert!(configured_hooks(&state).await.unwrap().is_empty());
    let interceptions: Vec<_> = state
        .config
        .sections
        .callback_settings
        .callbacks
        .iter()
        .filter_map(|name| InterceptionName::from_name(name))
        .collect();
    assert_eq!(
        interceptions,
        [
            InterceptionName::Compression,
            InterceptionName::CodeInterpreter,
            InterceptionName::Websearch,
        ]
    );
}

#[tokio::test]
async fn sdk_start_replaces_prior_hooks() {
    let state = started_state(&empty_config()).await;
    let slot = &state.sdk_callbacks;
    slot.replace("first", Some(entry("first"))).unwrap();
    assert!(slot.contains("first").unwrap());
    slot.replace("second", Some(entry("second"))).unwrap();
    let previous = slot.snapshot().unwrap();

    start(&state).await.unwrap();

    assert!(get_proxy_hook(&state.shared.proxy_logging, "parallel_request_limiter").is_some());
    assert!(!slot.contains("first").unwrap());
    assert!(slot.snapshot().unwrap().names().is_empty());
    assert_eq!(previous.names(), ["first", "second"]);
    assert_eq!(previous.deployment_hooks().len(), 2);
    assert_eq!(previous.agentic_callbacks().len(), 2);
    assert_eq!(previous.pre_request_hooks().len(), 2);
    assert_eq!(previous.search_short_circuits().len(), 2);
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}

const APORIA: &str = "litellm_settings:\n  callbacks: [aporia_prompt_injection]\n";
const LAKERA_BOTH: &str = "callback_settings:\n  lakera_prompt_injection:\n    api_key: sk-configured\n    category_thresholds:\n      jailbreak: 0.5\nlitellm_settings:\n  callbacks: [lakera_prompt_injection]\n  guardrails:\n    - injection:\n        callbacks: [lakera_prompt_injection]\n        default_on: true\n        callback_args:\n          lakera_prompt_injection:\n            api_key: sk-legacy\n";
const LIMITER_BOTH: &str = "litellm_settings:\n  callbacks: [dynamic_rate_limiter]\n  guardrails:\n    - limits:\n        callbacks: [dynamic_rate_limiter]\n        default_on: true\n";
const LIMITER_LEGACY: &str = "litellm_settings:\n  guardrails:\n    - limits:\n        callbacks: [dynamic_rate_limiter]\n        default_on: true\n";
const NOT_DEFAULT_ON: &str = "litellm_settings:\n  guardrails:\n    - injection:\n        callbacks: [lakera_prompt_injection]\n        callback_args:\n          lakera_prompt_injection:\n            api_key: sk-legacy\n";
const ARGS_FROM_ANOTHER_ITEM: &str = "litellm_settings:\n  guardrails:\n    - keys:\n        callbacks: [aporia_prompt_injection]\n        callback_args:\n          lakera_prompt_injection:\n            api_key: sk-other\n    - injection:\n        callbacks: [lakera_prompt_injection]\n        default_on: true\n";
const LOGGING_ONLY_PRESIDIO: &str = "litellm_settings:\n  guardrails:\n    - pii:\n        callbacks: [presidio]\n        default_on: true\n        logging_only: true\n        callback_args:\n          presidio:\n            language: en\n";
const LEGACY_LOGGERS: &str = "litellm_settings:\n  guardrails:\n    - logs:\n        callbacks: [prometheus, websearch_interception]\n        default_on: true\n";
const PROMETHEUS_BOTH: &str = "litellm_settings:\n  callbacks: [prometheus]\n  guardrails:\n    - logs:\n        callbacks: [prometheus]\n        default_on: true\n";
const TWICE_IN_CALLBACKS: &str = "litellm_settings:\n  callbacks: [presidio, pagerduty, presidio]\n  guardrails:\n    - pii:\n        callbacks: [presidio]\n        default_on: true\n";

#[tokio::test]
async fn hook_without_a_builder_stops_startup_naming_it() {
    let state = state_with("litellm_settings:\n  callbacks: [prometheus, presidio]\n");
    let Err(HookError::Registry(RegistryError::UnavailableAdapter { name })) =
        configured_hooks(&state).await
    else {
        panic!("the hook name has no builder yet");
    };
    assert_eq!(name, "presidio");
}

// one Lakera build per path: callback_settings for litellm_settings.callbacks, then the default_on item's callback_args
#[tokio::test]
async fn hook_lakera_builds_once_per_path() {
    let hooks = configured_hooks(&state_with(LAKERA_BOTH)).await.unwrap();
    let names: Vec<&str> = hooks.iter().map(|(name, _hook)| name.as_str()).collect();
    assert_eq!(
        names,
        ["lakera_prompt_injection", "lakera_prompt_injection"]
    );
    assert!(!addr_eq(Arc::as_ptr(&hooks[0].1), Arc::as_ptr(&hooks[1].1)));
    let classes: Vec<&str> = hooks
        .iter()
        .map(|(_name, hook)| hook.class_name())
        .collect();
    assert_eq!(classes, ["lakeraAI_Moderation", "lakeraAI_Moderation"]);
}

#[tokio::test]
async fn hook_aporia_builds_from_its_variables() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(APORIA)
    .unwrap();
    let environment = BTreeMap::from([
        ("APORIO_API_KEY".to_owned(), "ak-aporia".to_owned()),
        (
            "APORIO_API_BASE".to_owned(),
            "http://aporia.local".to_owned(),
        ),
    ]);
    let hooks = configured_hooks(&state_in(&config, environment))
        .await
        .unwrap();
    let [(name, hook)] = hooks.as_slice() else {
        panic!("aporia_prompt_injection builds one hook");
    };
    assert_eq!(name, "aporia_prompt_injection");
    assert_eq!(hook.class_name(), "AporiaGuardrail");
}

#[tokio::test]
async fn hook_aporia_without_its_variables_stops_startup() {
    let Err(HookError::ThirdPartyLegacy(error)) = configured_hooks(&state_with(APORIA)).await
    else {
        panic!("AporiaGuardrail() raises without APORIO_API_KEY");
    };
    assert_eq!(
        error.to_string(),
        "aporia_prompt_injection cannot start: the APORIO_API_KEY environment variable is not set"
    );
}

#[rstest]
#[case::lakera_in_both_builds_twice_configured_first(LAKERA_BOTH, &[
    ("lakera_prompt_injection", r#"{"api_key":"sk-configured","category_thresholds":{"jailbreak":0.5}}"#),
    ("lakera_prompt_injection", r#"{"api_key":"sk-legacy"}"#),
])]
#[case::limiter_in_both_builds_once(LIMITER_BOTH, &[("dynamic_rate_limiter", "null")])]
#[case::limiter_only_in_legacy_builds_there(LIMITER_LEGACY, &[("dynamic_rate_limiter", "null")])]
#[case::not_default_on_adds_nothing(NOT_DEFAULT_ON, &[])]
#[case::args_of_an_item_that_is_not_default_on(ARGS_FROM_ANOTHER_ITEM, &[
    ("lakera_prompt_injection", r#"{"api_key":"sk-other"}"#),
])]
#[case::logging_only_presidio_carries_the_flag(LOGGING_ONLY_PRESIDIO, &[
    ("presidio", r#"{"logging_only":true}"#),
])]
#[case::prometheus_builds_and_interceptions_do_not(LEGACY_LOGGERS, &[("prometheus", "null")])]
#[case::prometheus_in_both_builds_once(PROMETHEUS_BOTH, &[("prometheus", "null")])]
#[tokio::test]
async fn legacy_hooks_follow_the_configured_ones(
    #[case] source: &str,
    #[case] expected: &[(&str, &str)],
) {
    let (hooks, builds) = stub_hooks(source).await;
    let names: Vec<&str> = hooks.iter().map(|(name, _)| name.as_str()).collect();
    let built: Vec<(&str, &str)> = builds
        .iter()
        .map(|(hook, args)| (<&str>::from(hook), args.as_str()))
        .collect();
    let expected_names: Vec<&str> = expected.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, expected_names);
    assert_eq!(built, expected);
}

#[tokio::test]
async fn hook_listed_twice_shares_one_arc() {
    let (hooks, builds) = stub_hooks(TWICE_IN_CALLBACKS).await;
    assert_eq!(builds.len(), 2);
    let [(first, listed), (second, again), (third, legacy)] = hooks.as_slice() else {
        panic!("two configured positions and one legacy hook");
    };
    assert_eq!([first, second, third], ["presidio"; 3]);
    assert!(Arc::ptr_eq(listed, again));
    assert!(!Arc::ptr_eq(listed, legacy));
}

#[rstest]
#[case::listed_in_callbacks(
    "litellm_settings:\n  callbacks: [pagerduty, anthropic_cache_control_hook]\n"
)]
#[case::listed_by_a_legacy_guardrail(
    "litellm_settings:\n  guardrails:\n    - cache:\n        callbacks: [anthropic_cache_control_hook]\n        default_on: true\n"
)]
#[tokio::test]
async fn the_cache_control_hook_registers_no_proxy_hook(#[case] source: &str) {
    assert!(
        configured_hooks(&state_with(source))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_name_without_a_proxy_hook_is_left_out_and_built_once() {
    let state = state_with(
        "litellm_settings:\n  callbacks: [anthropic_cache_control_hook, presidio, anthropic_cache_control_hook]\n",
    );
    let mut builds = Vec::new();
    let hooks = configured(&state.config, &mut |name, _args| {
        builds.push(name);
        let built: HookBuild = if name == HookName::AnthropicCacheControlHook {
            Ok(None)
        } else {
            Ok(Some(stub_callback(<&str>::from(name))))
        };
        Box::pin(ready(built))
    })
    .await
    .unwrap();
    let names: Vec<&str> = hooks.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["presidio"]);
    assert_eq!(
        builds,
        [HookName::AnthropicCacheControlHook, HookName::Presidio]
    );
}

#[tokio::test]
async fn startup_passes_with_the_cache_control_hook_in_callbacks() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  callbacks: [anthropic_cache_control_hook]\n")
    .unwrap();
    let state = started_state(&config).await;
    assert!(get_proxy_hook(&state.shared.proxy_logging, "anthropic_cache_control_hook").is_none());
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}

// every request has spent the group's rpm this minute, so the project share is zero
struct SpentRouter;

#[async_trait]
impl DynamicLimitRouter for SpentRouter {
    async fn get_model_group_info(
        &self,
        _model_group: &str,
    ) -> Result<Option<ModelGroupLimits>, RouterReadError> {
        Ok(Some(ModelGroupLimits {
            rpm: Some(10),
            tpm: None,
        }))
    }

    async fn get_model_group_usage(
        &self,
        _model_group: &str,
    ) -> Result<(Option<i64>, Option<i64>), RouterReadError> {
        Ok((None, Some(10)))
    }

    fn get_model_info(&self, _id: &str) -> Option<String> {
        None
    }
}

const BOTH_LIMITERS: &str = "litellm_settings:\n  callbacks: [dynamic_rate_limiter, dynamic_rate_limiter_v3, dynamic_rate_limiter]\n";

#[tokio::test]
async fn each_limiter_name_builds_once_for_every_position() {
    let state = state_with(BOTH_LIMITERS);
    let hooks = configured_hooks(&state).await.unwrap();
    let [(first, legacy), (second, v3), (third, again)] = hooks.as_slice() else {
        panic!("three configured positions");
    };
    assert_eq!(
        [first, second, third],
        [
            "dynamic_rate_limiter",
            "dynamic_rate_limiter_v3",
            "dynamic_rate_limiter"
        ]
    );
    let limiters = &state.callback_loggers.limiters;
    let built_legacy = limiters.legacy();
    let built_v3 = limiters.v3();
    assert!(addr_eq(Arc::as_ptr(legacy), Arc::as_ptr(&built_legacy)));
    assert!(addr_eq(Arc::as_ptr(again), Arc::as_ptr(&built_legacy)));
    assert!(addr_eq(Arc::as_ptr(v3), Arc::as_ptr(&built_v3)));
    assert_eq!(built_legacy.class_name(), "_PROXY_DynamicRateLimitHandler");
    assert_eq!(built_v3.class_name(), "_PROXY_DynamicRateLimitHandlerV3");
    let rebuilt = hook_for(HookName::DynamicRateLimiterV3, None, &state)
        .await
        .unwrap()
        .expect("the v3 name registers a proxy hook");
    assert!(addr_eq(Arc::as_ptr(&rebuilt), Arc::as_ptr(&built_v3)));
}

#[tokio::test]
async fn the_v3_name_is_one_object_as_hook_and_as_logger() {
    let state = state_with("litellm_settings:\n  callbacks: [dynamic_rate_limiter_v3]\n");
    let loggers = &state.callback_loggers;
    let logger = loggers
        .resolve("dynamic_rate_limiter_v3", &BTreeMap::new())
        .unwrap()
        .expect("the v3 handler logs its token accounting");
    let hooks = configured_hooks(&state).await.unwrap();
    let [(_, hook)] = hooks.as_slice() else {
        panic!("one configured position");
    };
    assert!(addr_eq(Arc::as_ptr(hook), Arc::as_ptr(&logger)));
    let built = loggers.limiters.v3();
    assert_eq!(built.callback_name(), "_PROXY_DynamicRateLimitHandlerV3");
    // the legacy handler overrides no log event, so its name stays without a logger
    let legacy = loggers.resolve("dynamic_rate_limiter", &BTreeMap::new());
    assert!(legacy.unwrap().is_none());
}

#[tokio::test]
async fn startup_installs_the_dynamic_limiters_by_name() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(BOTH_LIMITERS)
    .unwrap();
    let state = started_state(&config).await;
    start(&state).await.unwrap();
    let listed = callbacks(&state.shared.proxy_logging).await;
    let limiters = &state.callback_loggers.limiters;
    let legacy = limiters.legacy();
    let v3 = limiters.v3();
    let installed = |built: *const ()| {
        listed
            .iter()
            .filter(|hook| addr_eq(Arc::as_ptr(hook), built))
            .count()
    };
    assert_eq!(installed(Arc::as_ptr(&legacy).cast()), 2);
    assert_eq!(installed(Arc::as_ptr(&v3).cast()), 1);
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}

#[tokio::test]
async fn the_pre_call_hook_refuses_a_request_the_handler_has_no_capacity_for() {
    let state = state_with("litellm_settings:\n  callbacks: [dynamic_rate_limiter]\n");
    let hook = legacy::build(
        &state.callback_loggers.limiters.inputs,
        Arc::new(SpentRouter),
    );
    let mut data: JsonMap = serde_json::from_str(r#"{"model": "gpt-4"}"#).unwrap();
    let call_type = HookCallType::Known(CallType::Acompletion);
    let Err(ProxyHookError::Proxy(refused)) =
        hook.pre_call(&project_key(), &mut data, call_type).await
    else {
        panic!("a spent share is a 429");
    };
    assert_eq!(refused.code, "429");
    assert!(
        refused.message.contains("over available RPM=0"),
        "{}",
        refused.message
    );
}

fn project_key() -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> =
        serde_json::from_str(r#"{"api_key": "sk-project"}"#).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

const V3_LIMITER: &str = "litellm_settings:\n  callbacks: [dynamic_rate_limiter_v3]\n";

#[tokio::test]
async fn the_v3_pre_call_claims_no_stash_for_a_body_without_a_model() {
    let state = state_with(V3_LIMITER);
    let hook = state.callback_loggers.limiters.v3();
    let mut data: JsonMap = serde_json::from_str(r#"{"litellm_call_id": "call-1"}"#).unwrap();
    let call_type = HookCallType::Known(CallType::Acompletion);
    let answer = hook.pre_call(&project_key(), &mut data, call_type).await;
    assert_eq!(answer.unwrap(), PreCallReturn::Unchanged);
    assert!(hook.stashes.is_empty());
}

#[tokio::test]
async fn the_v3_failure_hook_drops_the_stash_of_its_call() {
    let state = state_with(V3_LIMITER);
    let hook = state.callback_loggers.limiters.v3();
    let _claimed = hook.stashes.claim(Some("call-1"));
    let mut data: JsonMap =
        serde_json::from_str(r#"{"model": "gpt-4", "litellm_call_id": "call-1"}"#).unwrap();
    let error = ProxyHookError::Http {
        status: 500,
        detail: "the provider failed".to_owned(),
    };
    let key = project_key();
    let reply = hook.post_call_failure(&mut data, &error, &key, None);
    assert_eq!(reply.await.unwrap(), FailureReply::Original);
    assert!(hook.stashes.is_empty());
}

// a stream never reaches post_call_success, while a full reply's stash waits for it
#[rstest]
#[case::stream(true)]
#[case::full_reply(false)]
#[tokio::test]
async fn the_v3_success_event_drops_only_a_streamed_call_stash(#[case] stream: bool) {
    let state = state_with(V3_LIMITER);
    let hook = state.callback_loggers.limiters.v3();
    let _claimed = hook.stashes.claim(Some("call-1"));
    let mut payload: StandardLoggingPayload = serde_json::from_str(HEALTH_CHECK_PAYLOAD).unwrap();
    payload.litellm_call_id = Some("call-1".to_owned());
    let event = LoggerEvent {
        payload: Arc::new(payload),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream,
        guardrail_snapshot: None,
    };
    hook.async_log_success_event(Arc::new(event)).await.unwrap();
    assert_eq!(hook.stashes.is_empty(), stream);
}

#[tokio::test]
async fn a_stream_disconnect_drops_the_v3_stash_of_its_call() {
    let state = state_with(V3_LIMITER);
    let hook = state.callback_loggers.limiters.v3();
    let _claimed = hook.stashes.claim(Some("call-1"));
    let release = ProxySlotRelease {
        logging: Arc::clone(&state.shared.proxy_logging),
        call_id: "call-1".to_owned(),
    };
    release.release_on_disconnect(&project_key()).await.unwrap();
    assert!(hook.stashes.is_empty());
}

#[tokio::test]
async fn hook_azure_content_safety_builds_from_its_params() {
    let state = state_with(
        "litellm_settings:\n  callbacks: [azure_content_safety]\n  azure_content_safety_params:\n    endpoint: https://safety.example.com\n    api_key: oracle-azure-key\n",
    );
    let hooks = configured_hooks(&state).await.unwrap();
    let [(name, hook)] = hooks.as_slice() else {
        panic!("one configured position");
    };
    assert_eq!(name, "azure_content_safety");
    assert_eq!(hook.class_name(), "_PROXY_AzureContentSafety");
    assert!(hook.enforces_request_content());
}

#[tokio::test]
async fn hook_detect_prompt_injection_builds_once_for_both_positions() {
    let state = state_with(
        "litellm_settings:\n  callbacks: [detect_prompt_injection, prometheus, detect_prompt_injection]\n  prompt_injection_params:\n    heuristics_check: true\n",
    );
    let hooks = configured_hooks(&state).await.unwrap();
    let [(first_name, first), (second_name, second)] = hooks.as_slice() else {
        panic!("two configured positions");
    };
    assert_eq!(first_name, "detect_prompt_injection");
    assert_eq!(second_name, "detect_prompt_injection");
    assert_eq!(first.class_name(), "_OPTIONAL_PromptInjectionDetection");
    assert!(first.enforces_request_content());
    // one Arc, so the name's two positions share one heuristics pool
    assert!(Arc::ptr_eq(first, second));
}
