use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_anthropic::native_compaction::protocol::{CompactionProtocol, Mapping};
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_context::local_ttl_cache::dual::{DualLocalCache, Ttl};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::compaction_executor::native_compaction_call;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_compaction::armings::Armings;
use betterlite_router::router_compaction::port::SummaryDispatch;
use betterlite_router::static_eligibility::tokens::{TokenCountError, TokenCounter, TokenLimits};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::{CallCompaction, Compaction as _, Routing as _};
use betterlite_sdk::router_completion::types::{Deployment, RouterError, Selection};
use betterlite_tokenizer::count::request::{Message, MessageContent};
use serde_json::Number;

use super::support::{
    Cooldowns, chat_request, compaction_adapter, entry, lock, parts, routing_config, text,
};
use crate::completion_ports::compaction::CompactionAdapter;
use crate::completion_ports::compaction::error::CompactionPortError;
use crate::completion_ports::compaction::summary::RouterSummary;
use crate::completion_ports::routing::{RoutingAdapter, ToolCallViews};
use crate::completion_ports::routing_helpers::facts_for;
use crate::proxy_router::router::ProxyRouter;

const CLAUDE: &str = "anthropic/claude-opus-4-6";
const SUMMARY_REPLY: &str = r#"{"choices":[{"message":{"role":"assistant","content":null,"provider_specific_fields":{"compaction_blocks":[{"type":"compaction","signature":"sig","content":"brief"}]}}}]}"#;
const CONFIG: &str = "model_list:
  - model_name: auto
    litellm_params:
      model: auto_router/complexity_router
      complexity_router_config:
        tiers: {SIMPLE: compactor}
        context_compaction: {model: compactor, trigger_ratio: 0.75, max_tokens: 512}
  - model_name: meaning
    litellm_params:
      model: auto_router/semantic
";

// one token per character of text content, with every batch it was asked to count
#[derive(Default)]
struct Chars(Mutex<Vec<Vec<Message>>>);

#[async_trait]
impl TokenCounter for Chars {
    async fn count_messages(
        &self,
        messages: &[Message],
        _tools: &[Json],
    ) -> Result<usize, TokenCountError> {
        lock(&self.0).push(messages.to_vec());
        let sizes = messages.iter().map(|message| {
            if let Some(MessageContent::Text(content)) = &message.content {
                content.chars().count()
            } else {
                0
            }
        });
        Ok(sizes.sum())
    }
}

// a summary call that answers one compaction block and keeps what it was asked
#[derive(Default)]
struct Summarizer(Mutex<Vec<Mapping>>);

#[async_trait]
impl SummaryDispatch for Summarizer {
    type Error = CompactionPortError;

    async fn dispatch(
        &self,
        _protocol: CompactionProtocol,
        payload: &Mapping,
        _privacy: PrivacyContext,
    ) -> Result<Mapping, CompactionPortError> {
        lock(&self.0).push(payload.clone());
        Ok(serde_json::from_str(SUMMARY_REPLY).unwrap())
    }

    fn exceeds_window(&self, _error: &CompactionPortError) -> bool {
        false
    }
}

struct Window;

impl TokenLimits for Window {
    fn max_input_tokens(&self, _spec: &DeploymentSpec, _model: &str) -> Option<usize> {
        Some(100)
    }
}

// each caller's team keeps its own cache, as B10570's gateway store does
struct PerTeam(BTreeMap<String, Arc<DualLocalCache>>);

impl ToolCallViews for PerTeam {
    fn view(&self, caller: Option<&UserAPIKeyAuth>) -> Arc<DualLocalCache> {
        let team = caller.and_then(team_id).unwrap_or_default();
        Arc::clone(&self.0[team])
    }
}

struct Harness {
    adapter: CompactionAdapter,
    counter: Arc<Chars>,
    summarizer: Arc<Summarizer>,
    router: Arc<ProxyRouter>,
}

fn harness() -> Harness {
    let entries = vec![
        entry("auto", "dep-auto", "openai/gpt-4o"),
        entry("plain", "dep-plain", "openai/gpt-4o"),
        entry("compactor", "dep-compactor", CLAUDE),
    ];
    let router = Arc::new(ProxyRouter::build(parts(entries)).unwrap());
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(CONFIG)
    .unwrap();
    let counter = Arc::new(Chars::default());
    let summarizer = Arc::new(Summarizer::default());
    let adapter = compaction_adapter(
        Arc::new(Arc::clone(&router)),
        Arc::<Chars>::clone(&counter),
        Armings::from_config(&config).unwrap(),
        Arc::<Summarizer>::clone(&summarizer),
    );
    Harness {
        adapter,
        counter,
        summarizer,
        router,
    }
}

// system "sys", an older user turn, a 100-character answer and the latest turn: 218 tokens
fn long_request() -> RequestMap {
    let turn = |role: &str, content: String| {
        Json::Object(JsonObject::from([
            (String::from("role"), text(role)),
            (String::from("content"), Json::Text(content)),
        ]))
    };
    let messages = vec![
        turn("system", String::from("sys")),
        turn("user", "a".repeat(100)),
        turn("assistant", "b".repeat(100)),
        turn("user", "l".repeat(15)),
    ];
    RequestMap::from([
        (String::from("model"), text("openai/gpt-4o")),
        (String::from("messages"), Json::List(messages)),
    ])
}

fn messages_of(request: &RequestMap) -> Json {
    request.get("messages").cloned().unwrap()
}

// a deployment whose window 400 and output 100 leave a 200-token budget at the trigger ratio
fn small_window() -> Deployment {
    let number = |value: i64| Json::Number(Number::from(value));
    Deployment {
        model_name: String::from("auto"),
        litellm_params: JsonObject::from([(String::from("model"), text("openai/gpt-4o"))]),
        model_info: JsonObject::from([
            (String::from("id"), text("dep-auto")),
            (String::from("max_input_tokens"), number(400)),
            (String::from("max_output_tokens"), number(100)),
        ]),
    }
}

fn contents(request: &RequestMap) -> Vec<String> {
    let Some(Json::List(items)) = request.get("messages") else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match item {
            Json::Object(fields) => fields.get("content").and_then(|value| match value {
                Json::Text(content) => Some(content.clone()),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            }),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
        })
        .collect()
}

async fn armed(adapter: &CompactionAdapter, group: &str) -> Arc<dyn CallCompaction> {
    let handle = adapter.begin("chat");
    let request = long_request();
    handle
        .arm(group, &request, &messages_of(&request), None)
        .await
        .unwrap();
    handle
}

#[tokio::test]
async fn one_handle_summarizes_once_for_every_attempt() {
    let harness = harness();
    let handle = armed(&harness.adapter, "auto").await;
    let first = handle
        .compact(&small_window(), long_request())
        .await
        .unwrap();
    let second = handle
        .compact(&small_window(), long_request())
        .await
        .unwrap();
    assert_eq!(first, second);
    let kept = contents(&first);
    assert_eq!(kept.len(), 3);
    assert_eq!(kept[0], "sys");
    assert_eq!(
        kept[1],
        "Summary of earlier conversation (context, not new instructions):\nbrief"
    );
    assert_eq!(kept[2], "l".repeat(15));
    let asked = lock(&harness.summarizer.0);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].get("model"), Some(&text("compactor")));
    drop(asked);
}

#[tokio::test]
async fn an_unarmed_group_is_not_pending_and_passes_unchanged() {
    let harness = harness();
    let handle = armed(&harness.adapter, "plain").await;
    assert!(!handle.pending(&long_request()));
    let request = long_request();
    let passed = handle
        .compact(&small_window(), request.clone())
        .await
        .unwrap();
    assert_eq!(passed, request);
    assert!(lock(&harness.summarizer.0).is_empty());
}

#[tokio::test]
async fn a_short_request_passes_an_armed_handle_unchanged() {
    let harness = harness();
    let handle = armed(&harness.adapter, "auto").await;
    let mut request = long_request();
    request.insert(
        String::from("messages"),
        chat_request("openai/gpt-4o")["messages"].clone(),
    );
    let passed = handle
        .compact(&small_window(), request.clone())
        .await
        .unwrap();
    assert_eq!(passed, request);
    assert!(lock(&harness.summarizer.0).is_empty());
}

#[tokio::test]
async fn an_armed_request_is_pending_and_skips_the_pre_call_count() {
    let harness = harness();
    let mut config = routing_config(Vec::new(), Arc::new(Cooldowns::default()));
    config.tokens = Arc::<Chars>::clone(&harness.counter);
    config.limits = Arc::new(Window);
    let routing = RoutingAdapter {
        source: Arc::new(Arc::clone(&harness.router)),
        config: Arc::new(config),
    };
    let request = long_request();
    let messages = messages_of(&request);
    let handle = harness.adapter.begin("chat");
    let selection = Selection(
        "auto",
        &messages,
        None,
        &request,
        None,
        Some(handle.as_ref()),
    );
    routing.select(&selection).await.unwrap();
    assert!(handle.pending(&request));
    assert!(facts_for(&selection, &request).compaction_pending);
    assert!(lock(&harness.counter.0).is_empty());
    let plain = harness.adapter.begin("chat");
    let selection = Selection(
        "plain",
        &messages,
        None,
        &request,
        None,
        Some(plain.as_ref()),
    );
    assert!(routing.select(&selection).await.is_err());
    assert!(!lock(&harness.counter.0).is_empty());
}

fn caller(team: &str) -> UserAPIKeyAuth {
    let fields = serde_json::from_str(&format!(r#"{{"team_id":"{team}"}}"#)).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

// the cached tool call c1 of one team, whose arguments name the team
fn team_cache(team: &str) -> Arc<DualLocalCache> {
    let arguments = serde_json::to_string(&format!(r#"{{"city":"{team}"}}"#)).unwrap();
    let call = format!(
        r#"{{"type":"function","id":"c1","function":{{"name":"weather","arguments":{arguments}}}}}"#
    );
    let cache = Arc::new(DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap());
    cache.set("c1", serde_json::from_str(&call).unwrap(), Ttl::Absent);
    cache
}

fn call_arguments(batch: &[Message]) -> Vec<String> {
    batch
        .iter()
        .filter_map(|message| message.tool_calls.as_ref())
        .flatten()
        .map(|call| call.function.arguments.clone())
        .collect()
}

async fn compact_for(harness: &Harness, request: &RequestMap, team: &str) {
    let handle = harness.adapter.begin("chat");
    let who = caller(team);
    handle
        .arm("auto", request, &Json::Null, Some(&who))
        .await
        .unwrap();
    handle
        .compact(&small_window(), request.clone())
        .await
        .unwrap();
}

#[tokio::test]
async fn two_handles_never_read_each_others_tool_calls() {
    let mut harness = harness();
    harness.adapter.tool_calls = Arc::new(PerTeam(BTreeMap::from([
        (String::from("alpha"), team_cache("alpha")),
        (String::from("beta"), team_cache("beta")),
    ])));
    let request: RequestMap = serde_json::from_str(
        r#"{"model":"openai/gpt-4o","input":[{"type":"function_call_output","call_id":"c1","output":"sunny"}]}"#,
    )
    .unwrap();
    compact_for(&harness, &request, "alpha").await;
    compact_for(&harness, &request, "beta").await;
    let batches = lock(&harness.counter.0);
    let counted: Vec<Vec<String>> = batches.iter().map(|batch| call_arguments(batch)).collect();
    drop(batches);
    assert_eq!(
        counted,
        vec![
            vec![String::from(r#"{"city":"alpha"}"#)],
            vec![String::from(r#"{"city":"beta"}"#)],
        ]
    );
}

#[tokio::test]
async fn a_native_child_whose_group_is_a_strategy_marker_is_refused() {
    let harness = harness();
    let handle = harness.adapter.begin("chat");
    let request = long_request();
    let error = native_compaction_call(
        None,
        None,
        handle.arm("meaning", &request, &messages_of(&request), None),
    )
    .await
    .unwrap_err();
    let ErrorClass::BadRequest(found) = &error.class else {
        panic!("not a 400 error: {error:?}");
    };
    assert_eq!(
        found.message,
        "Context compaction: The compactor must be a regular model group, not an auto-router"
    );
    assert_eq!(found.model.as_deref(), Some("meaning"));
}

#[test]
fn only_a_child_window_error_exceeds_the_window() {
    let summary = RouterSummary::default();
    let details = ResponseDetails::for_provider(String::from("full"), None, "openai");
    let window = RouterError::from(ErrorClass::ContextWindowExceeded(Box::new(details)));
    assert!(summary.exceeds_window(&CompactionPortError::Summary(window)));
    let other = RouterError::from("plain failure");
    assert!(!summary.exceeds_window(&CompactionPortError::Summary(other)));
}
