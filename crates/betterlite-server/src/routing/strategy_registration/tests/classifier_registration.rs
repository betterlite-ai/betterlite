use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_router::capability_classifier::service::CapabilityRequest;
use betterlite_router::complexity_scoring::decision::RoutingDecisionCause;
use betterlite_router::llm_classifier::outcome::ClassifierOutcome;
use betterlite_router::llm_classifier::service::ClassifierRequest;
use betterlite_router::strategy_registration::complexity::classifier::Classifier;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use rstest::rstest;
use tracing::Level;
use tracing::instrument::WithSubscriber as _;

use crate::app::inference::evals::tests::capture;
use crate::app::inference::router_completion::tests::state_from;
use crate::health_readiness::tests::support::LogBuffer;
use crate::routing::strategy_registration::start;
use crate::state::ServerState;

pub(super) fn classified_router(kind: &str, settings: &str) -> String {
    format!(
        "model_list:
  - model_name: judged
    litellm_params:
      model: auto_router/complexity_router
      complexity_router_config:
        tiers: {{SIMPLE: small, MEDIUM: middle}}
        classifier_type: {kind}
        {settings}
"
    )
}

pub(super) async fn startup_log(state: &Arc<ServerState>) -> String {
    let log = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(Level::WARN)
        .with_ansi(false)
        .with_writer(log.clone())
        .finish();
    start(state).with_subscriber(subscriber).await.unwrap();
    log.contents()
}

pub(super) async fn registered(
    kind: &str,
    extra: &str,
    content: &str,
) -> (Arc<ServerState>, Serving) {
    let message = serde_json::to_string(content).unwrap();
    let body = format!(
        r#"{{"id":"verdict","model":"gpt-4o","object":"chat.completion","created":1,"choices":[{{"index":0,"message":{{"role":"assistant","content":{message}}},"finish_reason":"stop"}}]}}"#
    );
    let declared = classified_router(
        kind,
        "classifier_llm_config: {model: judge, timeout_ms: 10000}",
    );
    let (state, provider) = installed(&body, &|address| {
        format!(
            "{declared}{extra}
  - model_name: judge
    model_info: {{id: judge-id}}
    litellm_params:
      model: openai/gpt-4o
      api_base: http://{address}/v1
      api_key: judge-key
"
        )
    });
    startup_log(&state).await;
    (state, provider)
}

// a router installed from the yaml over one mock upstream, with the strategies left for the caller to start
pub(super) fn installed(
    body: &str,
    yaml: &dyn Fn(SocketAddr) -> String,
) -> (Arc<ServerState>, Serving) {
    let answer = reply("200 OK", &[("content-type", "application/json")], body);
    let provider = serve(answer, Duration::ZERO).unwrap();
    let source = format!(
        "{}router_settings:\n  routing_strategy: simple-shuffle\n",
        yaml(provider.address)
    );
    let state = state_from(&source, &BTreeMap::new());
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    // The production lifespan installs the full parameters, including the classifier declarations.
    let identity = &state.config.sections.deployment_identity;
    for (index, entry) in parts.entries.iter_mut().enumerate() {
        entry.litellm_params = identity
            .loaded_params(&state.config.document, index)
            .unwrap();
    }
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    (state, provider)
}

async fn assert_judge_called(state: &ServerState, provider: Serving) {
    let sent = capture(provider).await.unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer judge-key")
    );
    let calls = state.shared.router_calls.get().unwrap();
    let counts = calls.completion.counters.lock().unwrap();
    assert_eq!(counts.len(), 1);
    assert_eq!(counts.values().next().unwrap().total, 1);
}

#[rstest]
#[case::llm("llm", "")]
#[case::heuristic_first("heuristic_first", "        heuristic_first_max_tier: SIMPLE\n")]
#[case::hybrid("hybrid", "        hybrid_boundary_margin: 0.1\n")]
#[tokio::test]
async fn classifier_registered_llm(#[case] kind: &str, #[case] extra: &str) {
    let (state, provider) = registered(kind, extra, r#"{"tier":"MEDIUM"}"#).await;
    let live = state.shared.strategies.get().unwrap();
    let published = live.registration.published.load_full();
    let strategy = &published.complexity.entries["judged"][0].strategy;
    let Classifier::Llm(service) = &strategy.classifier else {
        panic!("expected a tier classifier");
    };
    // No local signal, so heuristic_first and hybrid also consult the judge.
    let request = ClassifierRequest {
        prompt: "Describe the winter plumage of birds that nest near the northern lake.",
        system_prompt: None,
        request_kwargs: None,
        messages: &[],
        markers: &[],
        encrypted_task: None,
    };
    let outcome = service.classify(&request).await;
    assert_judge_called(&state, provider).await;
    let ClassifierOutcome::Classified(verdict) = outcome.unwrap() else {
        panic!("the classifier used the default model");
    };
    assert_eq!(verdict.cause, RoutingDecisionCause::LlmClassifier);
    assert_eq!(verdict.tier.name(), "MEDIUM");
}

#[tokio::test]
async fn classifier_capability_model() {
    let extra =
        "        capability_classifier_config: {capable_tier: MEDIUM, base_threshold: 0.5}\n";
    let content = r#"{"crux":"quote the text","primary_rule":"SUP-1","capability_boundary":"supported","p_solve":0.9}"#;
    let (state, provider) = registered("capability", extra, content).await;
    let live = state.shared.strategies.get().unwrap();
    let published = live.registration.published.load_full();
    let strategy = &published.complexity.entries["judged"][0].strategy;
    let Classifier::Capability(service) = &strategy.classifier else {
        panic!("expected a capability classifier");
    };
    let request = CapabilityRequest {
        prompt: "Quote the opening sentence.",
        request_kwargs: None,
        messages: &[],
        markers: &[],
        encrypted_task: None,
    };
    let outcome = service.classify(&request).await;
    assert_judge_called(&state, provider).await;
    let verdict = outcome.unwrap();
    assert_eq!(verdict.cause, RoutingDecisionCause::CapabilityClassifier);
    assert_eq!(verdict.tier.name(), "SIMPLE");
}
