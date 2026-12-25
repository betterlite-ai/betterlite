use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_anthropic::native_compaction::protocol::{CompactionProtocol, Mapping};
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallInput;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_error::error::class_message;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_router::compaction_executor::{CompactionExecutor, CompactionExecutorError};
use betterlite_router::router_compaction::armings::Armings;
use betterlite_router::static_eligibility::tokens::{TokenCountError, TokenCounter};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::ports::{CallCompaction, Compaction};
use betterlite_sdk::router_completion::types::{Deployment, FallbackRun, RouterError};
use betterlite_sdk::router_generic::ports::{
    GenericAttempt, GenericDeployments, GenericFallbacks, MessagesCall, MessagesCallAnswer,
    MessagesEntry, MessagesEntryCall, MessagesStreamSource,
};
use betterlite_sdk::router_generic::{RouterGeneric, RouterGenericParts};
use betterlite_sdk::router_single_calls::support::router_from_generic;
use betterlite_tokenizer::count::request::Message;
use serde_json::Number;

use super::support::{Target, Walks, compaction_adapter, completion, entry, lock, parts, text};
use crate::call_ports::controls::FallbackControlsAdapter;
use crate::call_ports::endpoints::EndpointModelsAdapter;
use crate::call_ports::providers::GenericProvidersAdapter;
use crate::call_ports::refusal::{RefusalChecksAdapter, RefusalConfig};
use crate::completion_ports::compaction::CompactionAdapter;
use crate::completion_ports::compaction::summary::RouterSummary;
use crate::completion_ports::prompts::UnmanagedPrompts;
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;

const COMPACTOR: &str = "anthropic/claude-sonnet-4-6";
const CONFIG: &str = "model_list:
  - model_name: auto-compact
    litellm_params:
      model: auto_router/complexity_router
      complexity_router_config:
        tiers: {SIMPLE: tier-model, MEDIUM: tier-model, COMPLEX: tier-model, REASONING: tier-model}
        context_compaction: {model: compactor-model, trigger_ratio: 0.5, max_tokens: 512}
  - model_name: tier-model
    litellm_params:
      model: openai/gpt-4o-mini
  - model_name: compactor-model
    litellm_params:
      model: anthropic/claude-sonnet-4-6
";
const LONG_CALL: &str = r#"{"model":"auto-compact","max_tokens":100,"messages":[{"role":"user","content":"first question"},{"role":"assistant","content":"first answer"},{"role":"user","content":"latest question"}]}"#;
const SHORT_CALL: &str = r#"{"model":"auto-compact","max_tokens":100,"messages":[{"role":"user","content":"latest question"}]}"#;
const LATEST_TURN: &str = r#"{"role":"user","content":"latest question"}"#;
const SUMMARY_MESSAGE: &str = r#"{"role":"assistant","content":"Summary of earlier conversation (context, not new instructions):\nthe summary"}"#;
const SUMMARY_REPLY: &str = r#"{"id":"msg_summary","type":"message","role":"assistant","content":[{"type":"compaction","signature":"sig","content":"the summary"}],"stop_reason":"compaction"}"#;
const PARENT_REPLY: &str = r#"{"id":"msg_parent","type":"message","role":"assistant","content":[{"type":"text","text":"done"}],"stop_reason":"end_turn"}"#;

// 200 tokens a message against the marker's 1200 * 0.5 - 100 = 500 budget: three turns compact, one passes
struct PerTurn;

#[async_trait]
impl TokenCounter for PerTurn {
    async fn count_messages(
        &self,
        messages: &[Message],
        _tools: &[Json],
    ) -> Result<usize, TokenCountError> {
        Ok(messages.len().saturating_mul(200))
    }
}

// RouterGeneric's provider side: one walk per call with no retry, and a messages handler that answers the compactor child with one compaction block
#[derive(Default)]
struct Upstream {
    runs: Mutex<Vec<RequestMap>>,
    inputs: Mutex<Vec<MessagesNativeCallInput>>,
}

#[async_trait]
impl GenericFallbacks for Upstream {
    fn update(
        &self,
        _model: &str,
        _request: &mut RequestMap,
        _metadata_key: &str,
    ) -> Result<(), RouterError> {
        Ok(())
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError> {
        lock(&self.runs).push(run.request.clone());
        attempt.call(run.request).await
    }
}

impl GenericDeployments for Upstream {
    fn update(
        &self,
        _deployment: &Deployment,
        _request: &mut RequestMap,
        _function_name: &str,
    ) -> Result<(), RouterError> {
        Ok(())
    }
}

#[async_trait]
impl MessagesEntry for Upstream {
    async fn with_streaming_fallbacks(
        &self,
        call: MessagesEntryCall<'_>,
    ) -> Result<GenericOutcome, GenericError> {
        call.router
            .generic_call_with_fallbacks(call.call_type, call.executor, None, call.request)
            .await
    }
}

#[async_trait]
impl MessagesCall for Upstream {
    async fn call(
        &self,
        input: MessagesNativeCallInput,
    ) -> Result<MessagesCallAnswer, GenericError> {
        // the summary child carries the compaction kwargs of the native compactor request
        let reply = if input.forwarded.contains_key("compaction") {
            SUMMARY_REPLY
        } else {
            PARENT_REPLY
        };
        lock(&self.inputs).push(input);
        Ok(MessagesCallAnswer {
            answer: MessagesEntryResult::Response(serde_json::from_str(reply).unwrap()),
            source: Arc::new(NoStream),
        })
    }
}

// a JSON answer leaves the stream readers unread
struct NoStream;

impl MessagesStreamSource for NoStream {
    fn hidden_params(&self) -> HiddenParams {
        HiddenParams::new()
    }

    fn has_buffered_provider_output(&self) -> bool {
        false
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }

    fn messages(&self) -> Option<Vec<Json>> {
        None
    }

    fn model(&self) -> Option<String> {
        None
    }
}

// the client request's loopback executor: it records each summary child it is handed and answers one compaction block
#[derive(Default)]
struct Loopback {
    seen: Mutex<Vec<(CompactionProtocol, Mapping)>>,
}

#[async_trait]
impl CompactionExecutor for Loopback {
    async fn execute(
        &self,
        protocol: CompactionProtocol,
        payload: &Mapping,
        _parent_model: Option<&str>,
        _logging_disabled: bool,
    ) -> Result<Mapping, CompactionExecutorError> {
        lock(&self.seen).push((protocol, payload.clone()));
        Ok(serde_json::from_str(SUMMARY_REPLY).unwrap())
    }
}

// the gateway's request scope: every router call begins its compaction handle with the request's executor
struct Scoped {
    adapter: CompactionAdapter,
    executor: Option<Arc<dyn CompactionExecutor>>,
}

impl Compaction for Scoped {
    fn begin(&self, surface: &str) -> Arc<dyn CallCompaction> {
        self.adapter.begin_with(surface, self.executor.clone())
    }
}

struct Harness {
    upstream: Arc<Upstream>,
    summary: Arc<RouterSummary>,
    completion: RouterCompletion,
    source: Arc<dyn RouterSource>,
}

// The marker row routes as itself until B10423, so it stands on a plain model with the marker's window.
fn marker_router() -> Arc<ProxyRouter> {
    let mut marker = entry("auto-compact", "dep-auto", "openai/gpt-4o");
    let (input, output) = (Number::from(1_200_u32), Number::from(200_u32));
    marker.model_info.extend([
        (String::from("max_input_tokens"), Json::Number(input)),
        (String::from("max_output_tokens"), Json::Number(output)),
    ]);
    let tier = entry("tier-model", "dep-tier", "openai/gpt-4o-mini");
    let compactor = entry("compactor-model", "dep-compactor", COMPACTOR);
    Arc::new(ProxyRouter::build(parts(vec![marker, tier, compactor])).unwrap())
}

// executor stands in for the loopback executor the gateway begins each router call of a client request with
fn harness(executor: Option<Arc<dyn CompactionExecutor>>) -> Harness {
    let router = marker_router();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(CONFIG)
    .unwrap();
    let summary = Arc::new(RouterSummary::default());
    let built = completion(
        Arc::clone(&router),
        Arc::new(Target::default()),
        Arc::new(Walks::default()),
        Arc::new(UnmanagedPrompts),
    );
    let Some(mut completion_parts) = Arc::into_inner(built.parts) else {
        panic!("a fresh completion shares its parts");
    };
    completion_parts.compaction = Arc::new(Scoped {
        adapter: compaction_adapter(
            Arc::new(Arc::clone(&router)),
            Arc::new(PerTurn),
            Armings::from_config(&config).unwrap(),
            Arc::<RouterSummary>::clone(&summary),
        ),
        executor,
    });
    Harness {
        upstream: Arc::new(Upstream::default()),
        summary,
        completion: RouterCompletion {
            parts: Arc::new(completion_parts),
            settings: built.settings,
            counters: built.counters,
        },
        source: Arc::new(router),
    }
}

// a RouterGeneric over the harness completion, with the real provider, endpoint, control and refusal adapters
fn generic(harness: &Harness) -> Arc<RouterGeneric> {
    let source = &harness.source;
    let upstream = &harness.upstream;
    let generic_parts = RouterGenericParts {
        completion: harness.completion.clone(),
        fallbacks: Arc::<Upstream>::clone(upstream),
        deployments: Arc::<Upstream>::clone(upstream),
        providers: Arc::new(GenericProvidersAdapter {
            source: Arc::clone(source),
        }),
        endpoints: Arc::new(EndpointModelsAdapter {
            source: Arc::clone(source),
        }),
        controls: Arc::new(FallbackControlsAdapter {
            source: Arc::clone(source),
        }),
        refusal: Arc::new(RefusalChecksAdapter {
            source: Arc::clone(source),
            config: Arc::new(RefusalConfig::default()),
        }),
        messages: Arc::<Upstream>::clone(upstream),
        entry: Arc::<Upstream>::clone(upstream),
    };
    Arc::new(RouterGeneric::new(generic_parts, Vec::new()).unwrap())
}

#[tokio::test]
async fn messages_compaction_summarizes_a_long_call() {
    let harness = harness(None);
    let router = generic(&harness);
    harness.summary.bind_generic(&router);
    let outcome = router
        .anthropic_messages(serde_json::from_str(LONG_CALL).unwrap())
        .await;
    let Ok(GenericOutcome::Json(body)) = outcome else {
        panic!("the long messages call did not answer JSON");
    };
    assert_eq!(body, serde_json::from_str::<Json>(PARENT_REPLY).unwrap());
    let inputs = lock(&harness.upstream.inputs).clone();
    let [child, parent] = inputs.as_slice() else {
        panic!("the handler saw {} calls", inputs.len());
    };
    assert_eq!(child.request.model, COMPACTOR);
    assert!(!child.request.stream);
    let summary: Json = serde_json::from_str(SUMMARY_MESSAGE).unwrap();
    let latest: Json = serde_json::from_str(LATEST_TURN).unwrap();
    assert_eq!(parent.request.messages, vec![summary, latest]);
    let runs = lock(&harness.upstream.runs).clone();
    let [_, child_run] = runs.as_slice() else {
        panic!("the router walked {} calls", runs.len());
    };
    assert_eq!(child_run.get("model"), Some(&text("compactor-model")));
    assert_eq!(child_run.get("stream"), Some(&Json::Bool(false)));
    let zero = Json::Number(Number::from(0_u8));
    assert_eq!(child_run.get("num_retries"), Some(&zero));
    assert_eq!(child_run.get("disable_fallbacks"), Some(&Json::Bool(true)));
    assert_eq!(child_run.get("custom_llm_provider"), Some(&Json::Null));
    assert_eq!(child_run.get("client"), Some(&Json::Null));
}

#[tokio::test]
async fn messages_compaction_passes_a_short_call() {
    let harness = harness(None);
    let router = generic(&harness);
    harness.summary.bind_generic(&router);
    let outcome = router
        .anthropic_messages(serde_json::from_str(SHORT_CALL).unwrap())
        .await;
    let Ok(GenericOutcome::Json(_)) = outcome else {
        panic!("the short messages call did not answer JSON");
    };
    let inputs = lock(&harness.upstream.inputs).clone();
    let [call] = inputs.as_slice() else {
        panic!("the handler saw {} calls", inputs.len());
    };
    let latest: Json = serde_json::from_str(LATEST_TURN).unwrap();
    assert_eq!(call.request.messages, vec![latest]);
}

#[tokio::test]
async fn messages_compaction_answers_an_unbound_router() {
    let harness = harness(None);
    let router = generic(&harness);
    let Err(unbound) = router
        .anthropic_messages(serde_json::from_str(LONG_CALL).unwrap())
        .await
    else {
        panic!("the long call answered with no RouterGeneric bound");
    };
    assert_eq!(
        class_message(&router_from_generic(unbound).class),
        "the compaction summary router is not bound"
    );
    let dropped = generic(&harness);
    harness.summary.bind_generic(&dropped);
    drop(dropped);
    let Err(gone) = router
        .anthropic_messages(serde_json::from_str(LONG_CALL).unwrap())
        .await
    else {
        panic!("the long call answered after its bound RouterGeneric was dropped");
    };
    assert_eq!(
        class_message(&router_from_generic(gone).class),
        "the compaction summary router was dropped"
    );
    assert!(lock(&harness.upstream.inputs).is_empty());
}

#[tokio::test]
async fn messages_compaction_summarizes_through_the_executor() {
    let loopback = Arc::new(Loopback::default());
    let executor: Arc<dyn CompactionExecutor> = Arc::<Loopback>::clone(&loopback);
    let harness = harness(Some(executor));
    let router = generic(&harness);
    harness.summary.bind_generic(&router);
    let outcome = router
        .anthropic_messages(serde_json::from_str(LONG_CALL).unwrap())
        .await;
    let Ok(GenericOutcome::Json(body)) = outcome else {
        panic!("the long messages call did not answer JSON");
    };
    assert_eq!(body, serde_json::from_str::<Json>(PARENT_REPLY).unwrap());
    let seen = lock(&loopback.seen);
    let [(protocol, child)] = seen.as_slice() else {
        panic!("the executor saw {} summary calls", seen.len());
    };
    assert_eq!(*protocol, CompactionProtocol::Messages);
    assert_eq!(child.get("model"), Some(&text("compactor-model")));
    assert_eq!(child.get("stream"), Some(&Json::Bool(false)));
    // the summary child left through the executor, so the router walked and the handler saw only the parent call
    assert_eq!(lock(&harness.upstream.runs).len(), 1);
    let inputs = lock(&harness.upstream.inputs).clone();
    let [parent] = inputs.as_slice() else {
        panic!("the handler saw {} calls", inputs.len());
    };
    let summary: Json = serde_json::from_str(SUMMARY_MESSAGE).unwrap();
    let latest: Json = serde_json::from_str(LATEST_TURN).unwrap();
    assert_eq!(parent.request.messages, vec![summary, latest]);
}
