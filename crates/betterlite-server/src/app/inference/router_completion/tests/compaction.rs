use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_anthropic::native_compaction::protocol::CompactionProtocol;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_models::decisions::Json;
use betterlite_router::router_compaction::port::SummaryDispatch as _;
use betterlite_router_ports::completion_ports::compaction::error::CompactionPortError;
use betterlite_router_ports::completion_ports::compaction::summary::RouterSummary;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_completion::RouterCompletion;
use serde_json::Number;

use super::{
    ANSWER_JSON, assemble_with_targets, environment, json, json_request, model_of, object_fields,
    proxy_seam, response_body, state_from,
};
use crate::app::inference::attempt_logging::AttemptLogging;
use crate::app::inference::router_completion::attempt_exit;
use crate::state::ServerState;

const COMPACTOR: &str = "anthropic/claude-sonnet-4-6";
const SUMMARY_ANSWER: &str = r#"{"id":"summary","model":"claude-sonnet-4-6","object":"chat.completion","created":1,"choices":[{"index":0,"message":{"role":"assistant","content":"","provider_specific_fields":{"compaction_blocks":[{"type":"compaction","signature":"sig","content":"the summary"}]}},"finish_reason":"stop"}]}"#;
const SUMMARY_TEXT: &str =
    "Summary of earlier conversation (context, not new instructions):\nthe summary";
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
      api_key: deployment-key
  - model_name: compactor-model
    litellm_params:
      model: anthropic/claude-sonnet-4-6
      api_key: deployment-key
router_settings:
  routing_strategy: simple-shuffle
";

// answers the compactor with one compaction block; the parent fails `parent_failures` times first
struct Compacting {
    requests: Mutex<Vec<RequestMap>>,
    parent_failures: Mutex<usize>,
    reject_compactor: bool,
}

fn compacting(parent_failures: usize, reject_compactor: bool) -> Arc<Compacting> {
    Arc::new(Compacting {
        requests: Mutex::new(Vec::new()),
        parent_failures: Mutex::new(parent_failures),
        reject_compactor,
    })
}

impl Compacting {
    fn seen(&self) -> Vec<RequestMap> {
        self.requests.lock().unwrap().clone()
    }

    fn children(&self) -> Vec<RequestMap> {
        let all = self.seen();
        all.into_iter()
            .filter(|request| request.get("compaction").is_some())
            .collect()
    }

    fn parents(&self) -> Vec<RequestMap> {
        let all = self.seen();
        all.into_iter()
            .filter(|request| request.get("compaction").is_none())
            .collect()
    }
}

#[async_trait]
impl CallTarget for Compacting {
    fn name(&self) -> &'static str {
        "acompletion"
    }

    async fn call(
        &self,
        request: RequestMap,
        _logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        let model = model_of(&request);
        self.requests.lock().unwrap().push(request);
        if model == COMPACTOR {
            if self.reject_compactor {
                let details: ResponseDetails<400> = ResponseDetails::for_provider(
                    String::from("compactor rejected"),
                    Some(model),
                    "anthropic",
                );
                return Err(CallError::from(ErrorClass::BadRequest(Box::new(details))));
            }
            return Ok(CallOutcome::Response(json(SUMMARY_ANSWER)));
        }
        {
            let mut left = self.parent_failures.lock().unwrap();
            if *left > 0 {
                *left = left.saturating_sub(1);
                return Err(CallError::from(ErrorClass::InternalServer(Box::new(
                    ErrorContext {
                        message: String::from("parent failed"),
                        model: Some(model),
                        provider: Some(String::from("openai")),
                        max_retries: None,
                        num_retries: None,
                        body_type: None,
                        body_param: None,
                        body_code: None,
                    },
                ))));
            }
        }
        Ok(CallOutcome::Response(json(ANSWER_JSON)))
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.call(request, logging).await
    }
}

fn assembled(state: &Arc<ServerState>, target: &Arc<Compacting>) -> RouterCompletion {
    let seam = proxy_seam(state).unwrap();
    let async_stand_in = Arc::clone(target);
    let sync_stand_in = Arc::clone(target);
    let async_target: Arc<dyn CallTarget> = async_stand_in;
    let sync_target: Arc<dyn CallTarget> = sync_stand_in;
    let attempts = Arc::new(AttemptLogging {
        exit: Arc::new(attempt_exit(state, &seam).unwrap()),
    });
    assemble_with_targets(state, &seam, async_target, sync_target, attempts)
        .unwrap()
        .assembled
        .completion
}

fn router_state(settings: &str) -> Arc<ServerState> {
    let state = state_from(&format!("{CONFIG}{settings}"), &environment());
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    // betterlite-config declares no model_info token-limit keys, so the test hands the router its windows here
    for entry in &mut parts.entries {
        if matches!(entry.model_name.as_str(), "auto-compact" | "tier-model") {
            entry.model_info.insert(
                String::from("max_input_tokens"),
                Json::Number(Number::from(1_200_u32)),
            );
            entry.model_info.insert(
                String::from("max_output_tokens"),
                Json::Number(Number::from(200_u32)),
            );
        }
    }
    let router = ProxyRouter::build(parts).unwrap();
    assert!(state.shared.router.install(router));
    state
}

// five turns of about 400 tokens each against a 1200 token window, with a short latest turn
fn long_request(model: &str) -> RequestMap {
    let filler = "alpha ".repeat(400);
    json_request(&format!(
        r#"{{"model":"{model}","messages":[{{"role":"system","content":"be brief"}},{{"role":"user","content":"{filler}"}},{{"role":"assistant","content":"{filler}"}},{{"role":"user","content":"{filler}"}},{{"role":"assistant","content":"{filler}"}},{{"role":"user","content":"latest question"}}]}}"#
    ))
}

fn short_request(model: &str) -> RequestMap {
    json_request(&format!(
        r#"{{"model":"{model}","messages":[{{"role":"user","content":"hi"}}]}}"#
    ))
}

fn text_of(value: Option<&Json>) -> String {
    match value {
        Some(Json::Text(text)) => text.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            String::new()
        }
    }
}

// (role, content) of every message the target was sent
fn turns(request: &RequestMap) -> Vec<(String, String)> {
    let Some(Json::List(messages)) = request.get("messages") else {
        panic!("the request carries no messages");
    };
    messages
        .iter()
        .map(|message| {
            let Json::Object(fields) = message else {
                panic!("a message is no object");
            };
            (text_of(fields.get("role")), text_of(fields.get("content")))
        })
        .collect()
}

fn assert_compacted(request: &RequestMap) {
    assert_eq!(
        turns(request),
        vec![
            (String::from("system"), String::from("be brief")),
            (String::from("assistant"), String::from(SUMMARY_TEXT)),
            (String::from("user"), String::from("latest question")),
        ]
    );
}

#[tokio::test]
async fn compaction_summarizes_a_long_request() {
    let state = router_state("");
    let target = compacting(0, false);
    let completion = assembled(&state, &target);
    let request = long_request("auto-compact");
    let original = turns(&request);
    let body = response_body(completion.acompletion(request, None, None).await.unwrap());
    assert_eq!(text_of(object_fields(&body).get("id")), "answer");
    let seen = target.seen();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].get("compaction").is_some());
    assert!(seen[1].get("compaction").is_none());
    assert_eq!(model_of(&seen[0]), COMPACTOR);
    assert_eq!(target.children().len(), 1);
    assert_eq!(target.parents().len(), 1);
    let child = &seen[0];
    let Some(Json::Object(compaction)) = child.get("compaction") else {
        panic!("the compactor child carries no compaction option");
    };
    assert_eq!(text_of(compaction.get("type")), "summarize");
    assert_eq!(child.get("stream"), Some(&Json::Bool(false)));
    let Some(Json::Object(bucket)) = child.get("metadata") else {
        panic!("the compactor child carries no metadata");
    };
    assert_eq!(bucket.get("_disable_fallbacks"), Some(&Json::Bool(true)));
    assert!(!child.contains_key("disable_fallbacks"));
    assert_eq!(
        child.get("num_retries"),
        Some(&Json::Number(Number::from(0_u8)))
    );
    assert_eq!(child.get("timeout"), Some(&json("120.0")));
    let (_latest, older) = original.split_last().unwrap();
    assert_eq!(turns(child), older);
    assert_compacted(&seen[1]);
}

#[tokio::test]
async fn compaction_passes_a_short_request() {
    let state = router_state("");
    let target = compacting(0, false);
    let completion = assembled(&state, &target);
    response_body(
        completion
            .acompletion(short_request("auto-compact"), None, None)
            .await
            .unwrap(),
    );
    assert_eq!(target.seen().len(), 1);
    assert_eq!(target.children().len(), 0);
    assert_eq!(
        turns(&target.parents()[0]),
        vec![(String::from("user"), String::from("hi"))]
    );
}

#[tokio::test]
async fn compaction_passes_an_unarmed_group() {
    let state = router_state("");
    let target = compacting(0, false);
    let completion = assembled(&state, &target);
    response_body(
        completion
            .acompletion(long_request("tier-model"), None, None)
            .await
            .unwrap(),
    );
    assert_eq!(target.seen().len(), 1);
    assert_eq!(target.children().len(), 0);
    assert_eq!(
        turns(&target.parents()[0]),
        turns(&long_request("tier-model"))
    );
}

#[tokio::test]
async fn compaction_summarizes_once_per_call() {
    let state = router_state("  num_retries: 1\n");
    let target = compacting(1, false);
    let completion = assembled(&state, &target);
    response_body(
        completion
            .acompletion(long_request("auto-compact"), None, None)
            .await
            .unwrap(),
    );
    assert_eq!(target.children().len(), 1);
    let parents = target.parents();
    assert_eq!(parents.len(), 2);
    assert_compacted(&parents[0]);
    assert_compacted(&parents[1]);
}

#[tokio::test]
async fn compaction_keeps_a_pending_request_eligible() {
    let state = router_state("  enable_pre_call_checks: true\n");
    let target = compacting(0, false);
    let completion = assembled(&state, &target);
    response_body(
        completion
            .acompletion(long_request("auto-compact"), None, None)
            .await
            .unwrap(),
    );
    assert_eq!(target.children().len(), 1);
    assert_eq!(target.parents().len(), 1);
    assert_compacted(&target.parents()[0]);
    let Err(error) = completion
        .acompletion(long_request("tier-model"), None, None)
        .await
    else {
        panic!("a plain group answered a request over its window");
    };
    assert!(matches!(error.class, ErrorClass::ContextWindowExceeded(_)));
    assert_eq!(target.parents().len(), 1);
}

#[tokio::test]
async fn compaction_answers_the_summary_error() {
    let state = router_state("");
    let target = compacting(0, true);
    let completion = assembled(&state, &target);
    let Err(error) = completion
        .acompletion(long_request("auto-compact"), None, None)
        .await
    else {
        panic!("the call answered although the compactor failed");
    };
    assert!(matches!(error.class, ErrorClass::BadRequest(_)));
    assert_eq!(target.seen().len(), 1);
    assert_eq!(model_of(&target.seen()[0]), COMPACTOR);
    assert_eq!(target.parents().len(), 0);
}

#[tokio::test]
async fn the_summary_router_answers_an_error_until_bound_and_after_its_router_is_gone() {
    let state = router_state("");
    let target = compacting(0, false);
    let completion = assembled(&state, &target);
    let summary = RouterSummary::default();
    // a payload ChatCall reads, so the answer comes from the router the summary resolves
    let payload = json_request(r#"{"model":"tier-model","messages":[]}"#);
    let privacy = PrivacyContext::default();
    let Err(CompactionPortError::Summary(unbound)) = summary
        .dispatch(CompactionProtocol::Chat, &payload, privacy)
        .await
    else {
        panic!("an unbound summary router answered");
    };
    assert_eq!(
        unbound.to_string(),
        "the compaction summary router is not bound"
    );
    summary.bind(&completion);
    let Err(CompactionPortError::Summary(messages)) = summary
        .dispatch(CompactionProtocol::Messages, &payload, privacy)
        .await
    else {
        panic!("the summary router answered a messages summary with no RouterGeneric bound");
    };
    assert_eq!(
        messages.to_string(),
        "the compaction summary router is not bound"
    );
    drop(completion);
    let Err(CompactionPortError::Summary(gone)) = summary
        .dispatch(CompactionProtocol::Chat, &payload, privacy)
        .await
    else {
        panic!("the summary router answered after its router was dropped");
    };
    assert_eq!(
        gone.to_string(),
        "the compaction summary router was dropped"
    );
    assert!(target.seen().is_empty());
}
