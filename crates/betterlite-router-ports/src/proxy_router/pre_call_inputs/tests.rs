#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::source::CatalogStore;
use betterlite_openai::chat::ChatMessage;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::context_placement::error::PlacementError;
use betterlite_router::context_placement::request::RequestCounter as _;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_predicates::params::{ParamSupport as _, ResolvedProvider};
use betterlite_router::static_eligibility::filter::Cause;
use betterlite_router::static_eligibility::params::filter_supported_params;
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_router::static_eligibility::tokens::{
    TokenCountError, TokenCounter as _, TokenLimits as _,
};
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::{Message, TextInput, TokenRequest};
use betterlite_tokenizer::count::runtime::runtime_counter;
use serde_json::Number;

use super::{RouterParams, RouterTokenCounter, RouterTokenLimits};
use crate::proxy_router::parts::RouterParts;
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::{NoRouter, RouterSource};

const MESSAGES: &str = r#"[{"role":"system","content":"You are a helpful assistant."},{"role":"user","content":"What is the weather in Paris?"}]"#;

const TOOLS: &str = r#"[{"type":"function","function":{"name":"get_weather","description":"Get the weather in a city","parameters":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}}}]"#;

struct MissingRouter;

impl RouterSource for MissingRouter {
    fn current(&self) -> Result<Arc<ProxyRouter>, NoRouter> {
        Err(NoRouter)
    }
}

fn entry(model_name: &str, model: &str, model_info: JsonObject) -> ModelEntry {
    ModelEntry {
        model_name: model_name.to_owned(),
        litellm_params: JsonObject::from_iter([("model".to_owned(), Json::Text(model.to_owned()))]),
        model_info,
        extra: JsonObject::new(),
    }
}

fn build_router(entries: Vec<ModelEntry>) -> ProxyRouter {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .expect("the empty config loads");
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    parts.entries = entries;
    ProxyRouter::build(parts).expect("the router builds")
}

fn source_of(router: &Arc<ProxyRouter>) -> Arc<dyn RouterSource> {
    Arc::new(Arc::clone(router))
}

fn params_router() -> ProxyRouter {
    build_router(vec![
        entry("chat", "openai/gpt-4o", JsonObject::new()),
        entry("older", "openai/gpt-3.5-turbo-16k", JsonObject::new()),
    ])
}

fn window_info(id: &str, window: Json) -> JsonObject {
    JsonObject::from_iter([
        ("id".to_owned(), Json::Text(id.to_owned())),
        ("max_input_tokens".to_owned(), window),
    ])
}

fn spec(model: &str, model_info: JsonObject) -> DeploymentSpec {
    let litellm_params =
        JsonObject::from_iter([("model".to_owned(), Json::Text(model.to_owned()))]);
    DeploymentSpec::new(
        "external".to_owned(),
        litellm_params,
        model_info,
        JsonObject::new(),
        || "external-id".to_owned(),
    )
    .expect("the test deployment builds")
}

fn spec_named(router: &ProxyRouter, name: &str) -> DeploymentSpec {
    let snapshot = router.catalog_snapshot();
    snapshot
        .models
        .iter()
        .find(|spec| spec.model_name.as_str() == name)
        .cloned()
        .expect("the named deployment is in the catalog")
}

fn token_counter() -> RouterTokenCounter {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .expect("the empty config loads");
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
        .expect("the proxy policy resolves");
    let client =
        Arc::new(ProxiedClient::outbound(&Arc::new(policy)).expect("the proxy client builds"));
    let model_cost = Arc::new(CatalogStore::bundled());
    let counter =
        runtime_counter(&config, &client, &model_cost).expect("the runtime counter builds");
    RouterTokenCounter {
        counter: Arc::new(counter),
    }
}

const fn token_request<'request>(
    messages: &'request [Message],
    tools: Option<&'request [Json]>,
) -> TokenRequest<'request> {
    TokenRequest {
        model: "",
        custom_tokenizer: None,
        text: None,
        messages: Some(messages),
        count_response_tokens: Some(false),
        tools,
        tool_choice: None,
    }
}

#[test]
fn supported_params_list_response_format_by_model() {
    let router = Arc::new(params_router());
    let params = RouterParams {
        source: source_of(&router),
    };
    let supported = params
        .supported_openai_params("gpt-4o", "openai", None)
        .expect("gpt-4o is an openai model");
    assert!(supported.iter().any(|name| name == "response_format"));
    let older = params
        .supported_openai_params("gpt-3.5-turbo-16k", "openai", None)
        .expect("gpt-3.5-turbo-16k is an openai model");
    assert!(!older.iter().any(|name| name == "response_format"));
    let anthropic = params
        .supported_openai_params("claude-sonnet-4-5", "anthropic", None)
        .expect("the anthropic config has a list");
    assert!(anthropic.iter().any(|name| name == "cache_control"));
    assert!(!anthropic.iter().any(|name| name == "logit_bias"));
}

#[test]
fn base_model_adds_its_names_after_the_model_s() {
    let router = Arc::new(params_router());
    let params = RouterParams {
        source: source_of(&router),
    };
    let without_base = params
        .supported_openai_params("gpt-3.5-turbo-16k", "openai", None)
        .expect("the model has a parameter list");
    let with_base = params
        .supported_openai_params("gpt-3.5-turbo-16k", "openai", Some("gpt-4o"))
        .expect("the base model joins the same list");
    assert!(with_base.starts_with(&without_base));
    assert!(
        with_base[without_base.len()..]
            .iter()
            .any(|name| name == "response_format")
    );
}

#[test]
fn base_model_contributes_its_capability_flags() {
    let router = Arc::new(params_router());
    let params = RouterParams {
        source: source_of(&router),
    };
    let without_base = params
        .supported_openai_params("unknown-model-x", "openai", None)
        .expect("the unknown openai model gets its family's list");
    assert!(!without_base.iter().any(|name| name == "user"));
    let with_base = params
        .supported_openai_params("unknown-model-x", "openai", Some("gpt-4o"))
        .expect("the base model joins the same list");
    assert!(with_base.iter().any(|name| name == "user"));
}

#[test]
fn resolve_provider_reads_the_router_resolver() {
    let router = Arc::new(params_router());
    let params = RouterParams {
        source: source_of(&router),
    };
    assert_eq!(
        params.resolve_provider("openai/gpt-4o", None),
        Some(ResolvedProvider {
            model: "gpt-4o".to_owned(),
            custom_llm_provider: "openai".to_owned(),
        })
    );
    assert_eq!(params.resolve_provider("not-a-model", None), None);
    assert_eq!(
        params.resolve_provider("unmapped-model", Some("github_copilot")),
        Some(ResolvedProvider {
            model: "unmapped-model".to_owned(),
            custom_llm_provider: "github_copilot".to_owned(),
        })
    );
}

#[test]
fn a_groq_api_base_deployment_resolves_as_openai() {
    let router = Arc::new(params_router());
    let params = RouterParams {
        source: source_of(&router),
    };
    let resolved = params
        .resolve_provider("gpt-3.5-turbo-16k", None)
        .expect("the model resolves");
    assert_eq!(resolved.custom_llm_provider, "openai");
    let mut deployment = spec("gpt-3.5-turbo-16k", JsonObject::new());
    deployment.litellm_params.insert(
        "api_base".to_owned(),
        Json::Text("https://api.groq.com/openai/v1".to_owned()),
    );
    let facts = RequestFacts {
        messages: None,
        input: None,
        instructions: None,
        system: None,
        tools: Vec::new(),
        response_format: true,
        allowed_model_region: None,
        target_order: None,
        input_token_count: None,
        compaction_pending: false,
    };
    let mut causes = Vec::new();
    let kept = filter_supported_params(vec![deployment], &facts, false, &params, &mut causes);
    assert!(kept.is_empty());
    assert_eq!(
        causes,
        vec![Cause::UnsupportedParameter {
            model_name: "external".to_owned(),
            param: "response_format".to_owned(),
        }]
    );
}

#[test]
fn authenticating_provider_is_read_from_the_declaration() {
    let router = Arc::new(params_router());
    let params = RouterParams {
        source: source_of(&router),
    };
    assert!(params.is_authenticating_provider("github_copilot/gpt-4o", None));
    assert!(!params.is_authenticating_provider("openai/gpt-4o", None));
    assert!(params.is_authenticating_provider("gpt-4o", Some("github_copilot")));
}

#[test]
fn a_missing_router_answers_as_an_unmapped_model() {
    let params = RouterParams {
        source: Arc::new(MissingRouter),
    };
    assert!(!params.is_authenticating_provider("github_copilot/gpt-4o", None));
    assert_eq!(params.resolve_provider("openai/gpt-4o", None), None);
    assert_eq!(
        params.supported_openai_params("gpt-4o", "openai", None),
        None
    );
    let limits = RouterTokenLimits {
        source: Arc::new(MissingRouter),
    };
    let deployment = spec(
        "openai/gpt-4o",
        window_info("missing-window", Json::Number(Number::from(4096_u64))),
    );
    assert_eq!(limits.max_input_tokens(&deployment, "gpt-4o"), None);
}

#[test]
fn limits_answer_the_deployment_s_declared_window() {
    let router = Arc::new(params_router());
    let limits = RouterTokenLimits {
        source: source_of(&router),
    };
    let deployment = spec(
        "openai/gpt-4o",
        window_info("external-window", Json::Number(Number::from(4096_u64))),
    );
    assert_eq!(
        limits.max_input_tokens(&deployment, "gpt-4o"),
        Some(4096_usize)
    );
}

#[test]
fn limits_answer_the_catalog_window_without_a_declared_one() {
    let router = Arc::new(params_router());
    let limits = RouterTokenLimits {
        source: source_of(&router),
    };
    let deployment = spec(
        "openai/gpt-4o",
        JsonObject::from_iter([("id".to_owned(), Json::Text("catalog-window".to_owned()))]),
    );
    assert_eq!(
        limits.max_input_tokens(&deployment, "gpt-4o"),
        Some(128_000_usize)
    );
}

#[test]
fn limits_answer_no_window_for_an_unmapped_model() {
    let router = Arc::new(params_router());
    let limits = RouterTokenLimits {
        source: source_of(&router),
    };
    let deployment = spec(
        "openai/not-a-model",
        JsonObject::from_iter([("id".to_owned(), Json::Text("unmapped".to_owned()))]),
    );
    assert_eq!(limits.max_input_tokens(&deployment, "not-a-model"), None);
}

#[test]
fn limits_read_the_supplied_deployment_for_a_known_id() {
    let router = Arc::new(build_router(vec![entry(
        "windowed",
        "openai/gpt-4o",
        window_info("pinned-window", Json::Number(Number::from(4096_u64))),
    )]));
    let limits = RouterTokenLimits {
        source: source_of(&router),
    };
    let stale = spec(
        "openai/gpt-4o",
        window_info("pinned-window", Json::Number(Number::from(9999_u64))),
    );
    assert_eq!(limits.max_input_tokens(&stale, "gpt-4o"), Some(9999_usize));
}

#[test]
fn limits_reject_a_declared_window_that_is_not_an_integer() {
    let entries = [
        (
            "float-window",
            Json::Number(Number::from_f64(128_000.0_f64).expect("a finite float")),
        ),
        ("text-window", Json::Text("4096".to_owned())),
        ("bool-window", Json::Bool(true)),
        ("negative-window", Json::Number(Number::from(-1_i64))),
    ]
    .into_iter()
    .map(|(name, window)| entry(name, "openai/gpt-4o", window_info(name, window)))
    .collect();
    let router = Arc::new(build_router(entries));
    let limits = RouterTokenLimits {
        source: source_of(&router),
    };
    let float = spec_named(&router, "float-window");
    assert_eq!(limits.max_input_tokens(&float, "gpt-4o"), None);
    let text = spec_named(&router, "text-window");
    assert_eq!(limits.max_input_tokens(&text, "gpt-4o"), None);
    let boolean = spec_named(&router, "bool-window");
    assert_eq!(limits.max_input_tokens(&boolean, "gpt-4o"), None);
    let negative = spec_named(&router, "negative-window");
    assert_eq!(limits.max_input_tokens(&negative, "gpt-4o"), None);
}

#[test]
fn limits_accept_a_zero_declared_window() {
    let router = Arc::new(build_router(vec![entry(
        "zero-window",
        "openai/gpt-4o",
        window_info("zero-window", Json::Number(Number::from(0_u64))),
    )]));
    let limits = RouterTokenLimits {
        source: source_of(&router),
    };
    let deployment = spec_named(&router, "zero-window");
    assert_eq!(
        limits.max_input_tokens(&deployment, "gpt-4o"),
        Some(0_usize)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn token_counter_matches_the_runtime_counter_without_tools() {
    let router_counter = token_counter();
    let messages: Vec<Message> = serde_json::from_str(MESSAGES).expect("the messages parse");
    let counted = router_counter
        .count_messages(&messages, &[])
        .await
        .expect("the messages count");
    let expected = router_counter
        .counter
        .count(&token_request(&messages, None))
        .await
        .expect("the runtime request counts");
    assert_eq!(counted, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn token_counter_matches_the_runtime_counter_with_tools() {
    let router_counter = token_counter();
    let messages: Vec<Message> = serde_json::from_str(MESSAGES).expect("the messages parse");
    let tools: Vec<Json> = serde_json::from_str(TOOLS).expect("the tools parse");
    let without_tools = router_counter
        .count_messages(&messages, &[])
        .await
        .expect("the messages count");
    let counted = router_counter
        .count_messages(&messages, &tools)
        .await
        .expect("the messages and tools count");
    let expected = router_counter
        .counter
        .count(&token_request(&messages, Some(&tools)))
        .await
        .expect("the runtime request counts");
    assert_eq!(counted, expected);
    assert!(counted > without_tools);
}

#[tokio::test(flavor = "multi_thread")]
async fn token_counter_maps_counter_errors() {
    let router_counter = token_counter();
    let messages: Vec<Message> = serde_json::from_str(
        r#"[{"role":"user","content":[{"type":"image_url","image_url":{"url":"https://example.test/image.png"}}]}]"#,
    )
    .expect("the message parses");
    let error = router_counter
        .count_messages(&messages, &[])
        .await
        .expect_err("the block type is not counted");
    let TokenCountError::Counter(CountError::UnsupportedContent { kind }) = error else {
        panic!("expected the counter's unsupported content error");
    };
    assert_eq!(kind, "image_url");
}

#[tokio::test(flavor = "multi_thread")]
async fn request_counter_adds_the_out_of_band_text_to_the_messages() {
    let router_counter = token_counter();
    let chat: Vec<ChatMessage> = serde_json::from_str(MESSAGES).expect("the chat messages parse");
    let messages: Vec<Message> = serde_json::from_str(MESSAGES).expect("the messages parse");
    let message_tokens = router_counter
        .counter
        .count(&token_request(&messages, None))
        .await
        .expect("the runtime request counts");
    let input = TextInput::One("Answer in one word.".to_owned());
    let text_request = TokenRequest {
        model: "",
        custom_tokenizer: None,
        text: Some(&input),
        messages: None,
        count_response_tokens: Some(false),
        tools: None,
        tool_choice: None,
    };
    let text_tokens = router_counter
        .counter
        .count(&text_request)
        .await
        .expect("the runtime text counts");
    let alone = router_counter
        .count(&chat, "")
        .await
        .expect("the messages count");
    let with_text = router_counter
        .count(&chat, "Answer in one word.")
        .await
        .expect("the messages and the text count");
    let total = message_tokens
        .checked_add(text_tokens)
        .expect("the counts add");
    assert!(text_tokens > 0);
    assert_eq!(
        alone,
        u64::try_from(message_tokens).expect("the count fits")
    );
    assert_eq!(with_text, u64::try_from(total).expect("the count fits"));
}

#[tokio::test(flavor = "multi_thread")]
async fn request_counter_reports_a_failed_count() {
    let router_counter = token_counter();
    let chat: Vec<ChatMessage> = serde_json::from_str(
        r#"[{"role":"user","content":[{"type":"image_url","image_url":{"url":"https://example.test/image.png"}}]}]"#,
    )
    .expect("the message parses");
    let error = router_counter
        .count(&chat, "")
        .await
        .expect_err("the block type is not counted");
    assert_eq!(
        error,
        PlacementError::Count {
            message: "content block type image_url is not counted".to_owned(),
        }
    );
}
