#![cfg(test)]

use std::sync::{Arc, Mutex};

use betterlite_config::sections::prompt_cache_accounting::{CacheTtl, Settings};
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_native_execute::seams::{
    CacheControlHook as _, CacheControlOutcome, CacheControlRequest,
};
use betterlite_core::api::messages_native_transform::error::TransformError;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::{Extra, Json};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use rstest::rstest;

use super::super::cache::CacheInjection;
use super::super::host::AnthropicMessagesHost;
use super::{host, json};

const MODEL: &str = "claude-sonnet-4-5";
const CATALOG: &[u8] = br#"{
    "fallback_generalizations":{"rules":[{
        "name":"claude-family-baseline",
        "pattern":"^claude-sonnet-4-[0-9]+$",
        "model_info":{"litellm_provider":"anthropic","mode":"chat","supports_prompt_caching":true}
    }]},
    "claude-sonnet-4-5":{
        "litellm_provider":"anthropic","mode":"chat","supports_prompt_caching":true,
        "aliases":["claude-alias","claude-live","claude-sparse"]
    },
    "anthropic/claude-live":{"litellm_provider":"anthropic","mode":"chat","supports_prompt_caching":false},
    "anthropic/claude-sparse":{"litellm_provider":"anthropic","mode":"chat"},
    "claude-uncached":{
        "litellm_provider":"anthropic","mode":"chat","supports_prompt_caching":false,
        "aliases":["claude-enabled","claude-sonnet-4-7","claude-sonnet-4-5-2026-02-01"]
    },
    "anthropic/Claude-enabled":{"litellm_provider":"anthropic","mode":"chat","supports_prompt_caching":true},
    "custom":{"litellm_provider":"openai","mode":"chat","supports_prompt_cache_breakpoint":true,"aliases":["alternate","anthropic/gpt-5.7"]},
    "gpt-5.6":{"litellm_provider":"openai","mode":"chat","supports_prompt_cache_breakpoint":false}
}"#;
const TURNS: &str = r#"[{"role":"user","content":"hi"},{"role":"assistant","content":"hello"}]"#;
const USER_POINT: &str =
    r#"{"cache_control_injection_points":[{"location":"message","role":"user"}]}"#;
const MARKED_USER: &str = r#"[
    {"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]},
    {"role":"assistant","content":[{"type":"text","text":"hello"}]}
]"#;
const EXPLICIT_USER: &str = r#"[
    {"role":"user","content":[{"type":"text","text":"hi","prompt_cache_breakpoint":{"mode":"explicit"}}]},
    {"role":"assistant","content":[{"type":"text","text":"hello"}]}
]"#;
const ON: Settings = Settings {
    enabled: true,
    ttl: Some(CacheTtl::OneHour),
};

fn configured_host() -> AnthropicMessagesHost {
    let mut provider = host("");
    provider.catalog = Arc::new(ModelCatalog::parse(CATALOG, UnknownFields::Reject).unwrap());
    provider.map = Arc::new(ModelCostMap::parse(CATALOG).unwrap());
    provider.source = Arc::new(serde_json::from_slice(CATALOG).unwrap());
    provider
}

fn inject(
    model: &str,
    settings: Settings,
    kwargs: &mut Extra,
) -> Result<CacheControlOutcome, MessagesExecuteError> {
    let messages: Vec<Json> = serde_json::from_str(TURNS).map_err(TransformError::Json)?;
    let system = Json::Text("be brief".to_owned());
    CacheInjection {
        host: &configured_host(),
        keys: &Mutex::new(ModelCostKeys::default()),
        settings,
    }
    .maybe_inject_cache_control(CacheControlRequest {
        messages: &messages,
        system: Some(&system),
        kwargs,
        model,
        custom_llm_provider: None,
        tools: None,
        api_base: None,
    })
}

#[test]
fn configured_user_point_takes_priority_over_defaults() {
    let mut kwargs = serde_json::from_str(USER_POINT).unwrap();
    let outcome = inject(MODEL, ON, &mut kwargs).unwrap();
    assert_eq!(Json::List(outcome.messages), json(MARKED_USER));
    assert_eq!(outcome.system, Some(Json::Text("be brief".to_owned())));
    assert!(kwargs.is_empty());
}

#[test]
fn forwards_only_the_tool_point_and_keeps_other_kwargs() {
    let mut kwargs = serde_json::from_str(
        r#"{
            "enable_prompt_caching":true,
            "cache_control_injection_points":[
                {"location":"message","role":"user"},
                {"location":"tool_config","control":{"type":"ephemeral","ttl":"5m"}}
            ],
            "timeout":20
        }"#,
    )
    .unwrap();
    let outcome = inject(MODEL, Settings::default(), &mut kwargs).unwrap();
    assert_eq!(Json::List(outcome.messages), json(MARKED_USER));
    let remaining = json(
        r#"{
        "cache_control_injection_points":[{"location":"tool_config","control":{"type":"ephemeral","ttl":"5m"}}],
        "timeout":20
    }"#,
    );
    assert_eq!(Json::Object(kwargs), remaining);
}

fn assert_defaults(outcome: CacheControlOutcome, control: &str) {
    let system = json(&format!(
        r#"[{{"type":"text","text":"be brief","cache_control":{control}}}]"#
    ));
    let messages = json(&format!(
        r#"[
        {{"role":"user","content":[{{"type":"text","text":"hi"}}]}},
        {{"role":"assistant","content":[{{"type":"text","text":"hello","cache_control":{control}}}]}}
    ]"#
    ));
    assert_eq!(outcome.system, Some(system));
    assert_eq!(Json::List(outcome.messages), messages);
}

#[rstest]
#[case::canonical(MODEL)]
#[case::unmapped_family("claude-sonnet-4-8")]
#[case::unexpanded_alias("claude-alias")]
#[case::qualified_alias_without_flag("claude-sparse")]
#[case::qualified_alias_enabled("claude-enabled")]
fn global_ttl_marks_system_and_last_turn(#[case] model: &str) {
    let mut kwargs = Extra::new();
    let outcome = inject(model, ON, &mut kwargs).unwrap();
    assert_defaults(outcome, r#"{"type":"ephemeral","ttl":"1h"}"#);
    assert!(kwargs.is_empty());
}

#[test]
fn request_flag_enables_defaults_and_is_consumed() {
    let mut kwargs = serde_json::from_str(r#"{"enable_prompt_caching":true}"#).unwrap();
    let outcome = inject(MODEL, Settings::default(), &mut kwargs).unwrap();
    assert_defaults(outcome, r#"{"type":"ephemeral"}"#);
    assert!(kwargs.is_empty());
}

#[test]
fn disabled_leaves_messages_and_system_unchanged() {
    let mut kwargs = Extra::new();
    let outcome = inject(MODEL, Settings::default(), &mut kwargs).unwrap();
    assert_eq!(Json::List(outcome.messages), json(TURNS));
    assert_eq!(outcome.system, Some(Json::Text("be brief".to_owned())));
    assert!(kwargs.is_empty());
}

#[rstest]
#[case::canonical("claude-uncached")]
#[case::alias_before_family("claude-sonnet-4-7")]
#[case::alias_before_stripped_name("claude-sonnet-4-5-2026-02-01")]
#[case::qualified_alias_disabled("claude-live")]
fn unsupported_claude_skips_defaults(#[case] model: &str) {
    let mut kwargs = Extra::new();
    let outcome = inject(model, ON, &mut kwargs).unwrap();
    assert_eq!(Json::List(outcome.messages), json(TURNS));
    assert_eq!(outcome.system, Some(Json::Text("be brief".to_owned())));
}

#[rstest]
#[case::canonical("custom")]
#[case::catalog_alias("alternate")]
fn catalog_breakpoint_flag_selects_explicit_mode(#[case] model: &str) {
    let mut kwargs = serde_json::from_str(USER_POINT).unwrap();
    let outcome = inject(model, Settings::default(), &mut kwargs).unwrap();
    assert_eq!(Json::List(outcome.messages), json(EXPLICIT_USER));
    assert_eq!(
        Json::Object(kwargs),
        json(r#"{"prompt_cache_options":{"mode":"explicit"}}"#)
    );
}

#[test]
fn catalog_denial_overrides_gpt_version() {
    let mut kwargs = serde_json::from_str(USER_POINT).unwrap();
    let outcome = inject("gpt-5.6", Settings::default(), &mut kwargs).unwrap();
    assert_eq!(Json::List(outcome.messages), json(MARKED_USER));
    assert!(kwargs.is_empty());
}

#[rstest]
#[case::provider_prefix("openai/gpt-5.7", None, None, true)]
#[case::prefix_before_alias("anthropic/gpt-5.7", None, None, false)]
#[case::environment("openai/gpt-5.7", Some("https://proxy.test"), None, false)]
#[case::request_base(
    "openai/gpt-5.7",
    Some("https://proxy.test"),
    Some("https://api.openai.com"),
    true
)]
#[case::unknown_prefix("other/gpt-5.7", None, None, false)]
fn breakpoint_dialect_uses_host_and_call(
    #[case] model: &str,
    #[case] environment_base: Option<&str>,
    #[case] api_base: Option<&str>,
    #[case] explicit: bool,
) {
    let mut provider = configured_host();
    if let Some(base) = environment_base {
        provider
            .environment
            .insert("OPENAI_BASE_URL".to_owned(), base.to_owned());
    }
    let mut kwargs = serde_json::from_str(USER_POINT).unwrap();
    let messages = serde_json::from_str::<Vec<Json>>(TURNS).unwrap();
    let outcome = CacheInjection {
        host: &provider,
        keys: &Mutex::new(ModelCostKeys::default()),
        settings: Settings::default(),
    }
    .maybe_inject_cache_control(CacheControlRequest {
        messages: &messages,
        system: None,
        kwargs: &mut kwargs,
        model,
        custom_llm_provider: None,
        tools: None,
        api_base,
    })
    .unwrap();
    assert_eq!(kwargs.contains_key("prompt_cache_options"), explicit);
    let expected = if explicit { EXPLICIT_USER } else { MARKED_USER };
    assert_eq!(Json::List(outcome.messages), json(expected));
}

#[test]
fn tool_breakpoint_suppresses_defaults() {
    let messages = serde_json::from_str::<Vec<Json>>(TURNS).unwrap();
    let tools = [json(
        r#"{"name":"lookup","cache_control":{"type":"ephemeral"}}"#,
    )];
    let outcome = CacheInjection {
        host: &configured_host(),
        keys: &Mutex::new(ModelCostKeys::default()),
        settings: ON,
    }
    .maybe_inject_cache_control(CacheControlRequest {
        messages: &messages,
        system: None,
        kwargs: &mut Extra::new(),
        model: MODEL,
        custom_llm_provider: Some("anthropic"),
        tools: Some(&tools),
        api_base: None,
    })
    .unwrap();
    assert_eq!(outcome.messages, messages);
    assert_eq!(outcome.system, None);
}

#[test]
fn invalid_flag_raises_and_preserves_kwargs() {
    let mut kwargs = serde_json::from_str(r#"{"enable_prompt_caching":"true"}"#).unwrap();
    let Err(MessagesExecuteError::Raised(error)) = inject(MODEL, ON, &mut kwargs) else {
        panic!("a string flag must raise an exception");
    };
    assert_eq!(error.class, "Exception");
    assert_eq!(error.message, "enable_prompt_caching is not a boolean");
    assert_eq!(error.status, None);
    assert_eq!(
        kwargs.get("enable_prompt_caching"),
        Some(&Json::Text("true".to_owned()))
    );
}
