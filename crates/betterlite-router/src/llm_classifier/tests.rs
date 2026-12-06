#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::complexity_scoring as scoring_section;
use betterlite_config::sections::llm_classifier as section;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatMessage, ContentPart, MessageContent, Role};
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::time::timeout;

use crate::classifier_context::settings::ContextSettings;
use crate::classifier_verdict::call::RequestKwargs;
use crate::complexity_scoring::classify::Scorer;
use crate::complexity_scoring::config as scoring_config;
use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::tier_definitions::checks::ClassifierFallback;
use crate::tier_definitions::model::{TierDefinition, TierSet};

use super::call::{ClassifierCall, ClassifierCallError, ClassifierCompletion, ClassifierReply};
use super::circuit::ClassifierCircuit;
use super::error::ClassifierError;
use super::outcome::{Classification, ClassifierOutcome};
use super::service::{ClassifierRequest, ClassifierService};
use super::settings::{Settings, SettingsInputs};

// a prompt long enough to clear the short token signal and free of every default keyword
const NEUTRAL: &str = "zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz zzzz";

enum Reply {
    Verdict {
        content: &'static str,
        cost: Option<&'static str>,
    },
    Timeout,
    Failed,
    Cancelled,
    Slow,
}

#[derive(Default)]
struct ScriptedCompletion {
    replies: Mutex<VecDeque<Reply>>,
    calls: Mutex<Vec<ClassifierCall>>,
}

impl ScriptedCompletion {
    fn new(replies: Vec<Reply>) -> Self {
        Self {
            replies: Mutex::new(VecDeque::from(replies)),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn call_count(&self) -> usize {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    fn last_call(&self) -> ClassifierCall {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last()
            .cloned()
            .expect("the classifier was never called")
    }
}

#[async_trait]
impl ClassifierCompletion for ScriptedCompletion {
    async fn complete(
        &self,
        call: &ClassifierCall,
    ) -> Result<ClassifierReply, ClassifierCallError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call.clone());
        let scripted = self
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        match scripted {
            Some(Reply::Verdict { content, cost }) => Ok(ClassifierReply {
                content: content.to_owned(),
                cost: cost.map(|text| text.parse::<Decimal>().expect("a decimal cost")),
            }),
            Some(Reply::Timeout) => Err(ClassifierCallError::Timeout),
            Some(Reply::Failed) => Err(ClassifierCallError::Failed {
                message: "the provider failed".to_owned(),
            }),
            Some(Reply::Cancelled) => Err(ClassifierCallError::Cancelled),
            Some(Reply::Slow) => {
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(ClassifierReply {
                    content: "{\"tier\": \"SIMPLE\"}".to_owned(),
                    cost: None,
                })
            }
            None => Err(ClassifierCallError::Failed {
                message: "no scripted reply".to_owned(),
            }),
        }
    }
}

struct Fixture {
    kind: section::ClassifierType,
    fallback: section::ClassifierFallback,
    code_weight: f64,
    simple_weight: f64,
    boundaries: Option<[f64; 3]>,
    threshold: Option<&'static str>,
    margin: Option<f64>,
    vision: bool,
    vision_supported: bool,
    timeout_ms: u64,
    cooldown_seconds: f64,
    fallback_tier: Option<&'static str>,
}

impl Default for Fixture {
    fn default() -> Self {
        Self {
            kind: section::ClassifierType::Llm,
            fallback: section::ClassifierFallback::Heuristic,
            code_weight: 1.0,
            simple_weight: 0.0,
            boundaries: None,
            threshold: None,
            margin: None,
            vision: false,
            vision_supported: false,
            timeout_ms: 100,
            cooldown_seconds: 30.0,
            fallback_tier: None,
        }
    }
}

fn fixture(f: &Fixture) -> (Settings, Scorer) {
    let scoring_input = scoring_section::Config {
        dimension_weights: Some(BTreeMap::from([
            ("codePresence".to_owned(), f.code_weight),
            ("simpleIndicators".to_owned(), f.simple_weight),
        ])),
        code_keywords: Some(vec!["api".to_owned()]),
        simple_keywords: Some(vec!["hello".to_owned()]),
        tier_boundaries: f.boundaries.map(|edges| {
            BTreeMap::from([
                ("simple_medium".to_owned(), edges[0]),
                ("medium_complex".to_owned(), edges[1]),
                ("complex_reasoning".to_owned(), edges[2]),
            ])
        }),
        ..scoring_section::Config::default()
    };
    let scoring = scoring_config::Config::resolve(&scoring_input)
        .expect("the fixture scoring config resolves");
    let boundaries = scoring.tier_boundaries;
    let scorer = Scorer::new(scoring).expect("the fixture scorer compiles");
    let tiers = build_tiers(f.fallback_tier);
    let classifier = section::Config {
        classifier_type: f.kind,
        classifier_llm_config: Some(section::LlmConfig {
            model: "judge-model".to_owned(),
            vision: section::VisionConfig {
                enabled: f.vision,
                max_images: 1,
            },
            reasoning_effort: None,
            timeout_ms: f.timeout_ms,
            circuit_breaker_enabled: true,
            circuit_breaker_cooldown_seconds: f.cooldown_seconds,
            classification_rubric: None,
            system_prompt: None,
        }),
        classifier_fallback: f.fallback,
    };
    let settings = Settings::resolve(&SettingsInputs {
        classifier: &classifier,
        tiers: &tiers,
        boundaries,
        heuristic_first_max_tier: f.threshold,
        hybrid_boundary_margin: f.margin,
        classification_prompt: None,
        classification_examples: None,
        context: ContextSettings::default(),
        model_declares_vision_support: f.vision_supported,
    })
    .expect("the fixture classifier settings resolve");
    (settings, scorer)
}

fn build_tiers(fallback_tier: Option<&str>) -> TierSet {
    let definitions = fallback_tier.map(|name| {
        vec![TierDefinition {
            name: name.to_owned(),
            description: Some("the configured premium pool".to_owned()),
        }]
    });
    TierSet {
        definitions,
        pools: BTreeMap::new(),
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: fallback_tier.map(str::to_owned),
    }
}

fn clock_fn(clock: Arc<AtomicU64>) -> Arc<dyn Fn() -> f64 + Send + Sync> {
    Arc::new(move || {
        let millis = clock.load(Ordering::SeqCst);
        f64::from(u32::try_from(millis).unwrap_or(u32::MAX)) / 1000.0
    })
}

fn harness(
    f: &Fixture,
    replies: Vec<Reply>,
) -> (ClassifierService, Arc<ScriptedCompletion>, Arc<AtomicU64>) {
    let (settings, scorer) = fixture(f);
    let completion = Arc::new(ScriptedCompletion::new(replies));
    let completion_port: Arc<dyn ClassifierCompletion> = Arc::clone(&completion);
    let clock = Arc::new(AtomicU64::new(0));
    let service = ClassifierService::new(
        settings,
        scorer,
        completion_port,
        clock_fn(Arc::clone(&clock)),
    );
    (service, completion, clock)
}

fn request<'request>(
    prompt: &'request str,
    messages: &'request [ChatMessage],
    kwargs: Option<&'request RequestKwargs>,
) -> ClassifierRequest<'request> {
    ClassifierRequest {
        prompt,
        system_prompt: Some("answer carefully"),
        request_kwargs: kwargs,
        messages,
        markers: &[],
        encrypted_task: false,
    }
}

fn classified(outcome: &ClassifierOutcome) -> &Classification {
    match outcome {
        ClassifierOutcome::Classified(classification) => classification,
        ClassifierOutcome::DefaultModelFallback { signal } => {
            panic!("expected a classification, got the default-model fallback {signal:?}")
        }
    }
}

fn image_message(url: &str) -> ChatMessage {
    let source = format!("{{\"type\":\"image_url\",\"image_url\":{{\"url\":\"{url}\"}}}}");
    let part: ContentPart = serde_json::from_str(&source).expect("an image part");
    ChatMessage {
        role: Role::User,
        content: Some(MessageContent::Parts(vec![part])),
        name: None,
        tool_calls: None,
        tool_call_id: None,
        passthrough: IndexMap::new(),
    }
}

fn attribution_kwargs() -> RequestKwargs {
    let mut metadata = IndexMap::new();
    metadata.insert(
        "user_api_key".to_owned(),
        Json::Text("sk-caller-key".to_owned()),
    );
    metadata.insert(
        "user_api_key_budget_reservation".to_owned(),
        Json::Text("parent-reservation".to_owned()),
    );
    let mut body = IndexMap::new();
    body.insert("api_key".to_owned(), Json::Text("sk-secret".to_owned()));
    body.insert("model".to_owned(), Json::Text("gpt-4o".to_owned()));
    let mut proxy = IndexMap::new();
    proxy.insert("body".to_owned(), Json::Object(body));
    let mut kwargs = IndexMap::new();
    kwargs.insert("metadata".to_owned(), Json::Object(metadata));
    kwargs.insert("proxy_server_request".to_owned(), Json::Object(proxy));
    kwargs.insert(
        "litellm_session_id".to_owned(),
        Json::Text("session-7".to_owned()),
    );
    kwargs.insert("turn_off_message_logging".to_owned(), Json::Bool(true));
    kwargs
}

fn object(value: &Json) -> &IndexMap<String, Json> {
    match value {
        Json::Object(fields) => fields,
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            panic!("expected a JSON object, got {value:?}")
        }
    }
}

#[derive(Clone, Copy)]
enum Behavior {
    LlmSuccess,
    CostLandsOnTheCaller,
    RedactedAttribution,
    HeuristicFirstShortCircuit,
    HeuristicFirstNeedsSignal,
    HeuristicFirstAboveThreshold,
    HybridShortCircuit,
    HybridNearBoundaryCallsLlm,
    InlineImageForcesLlm,
    RemoteImageDoesNotForce,
    FailedCallsFallBackToScorer,
    TimeoutOpensCircuitAndWarns,
    DefaultModelFallbackKeepsWarning,
    CustomFallbackTierWins,
    HeuristicKindSkipsClassifier,
}

#[rstest]
#[case::llm_success(Behavior::LlmSuccess)]
#[case::cost_lands_on_the_caller(Behavior::CostLandsOnTheCaller)]
#[case::redacted_attribution(Behavior::RedactedAttribution)]
#[case::heuristic_first_short_circuit(Behavior::HeuristicFirstShortCircuit)]
#[case::heuristic_first_needs_signal(Behavior::HeuristicFirstNeedsSignal)]
#[case::heuristic_first_above_threshold(Behavior::HeuristicFirstAboveThreshold)]
#[case::hybrid_short_circuit(Behavior::HybridShortCircuit)]
#[case::hybrid_near_boundary_calls_llm(Behavior::HybridNearBoundaryCallsLlm)]
#[case::inline_image_forces_llm(Behavior::InlineImageForcesLlm)]
#[case::remote_image_does_not_force(Behavior::RemoteImageDoesNotForce)]
#[case::failed_calls_fall_back_to_scorer(Behavior::FailedCallsFallBackToScorer)]
#[case::timeout_opens_circuit_and_warns(Behavior::TimeoutOpensCircuitAndWarns)]
#[case::default_model_fallback_keeps_warning(Behavior::DefaultModelFallbackKeepsWarning)]
#[case::custom_fallback_tier_wins(Behavior::CustomFallbackTierWins)]
#[case::heuristic_kind_skips_classifier(Behavior::HeuristicKindSkipsClassifier)]
#[tokio::test]
async fn llm_classifier_behaviors(#[case] behavior: Behavior) {
    match behavior {
        Behavior::LlmSuccess => {
            let (service, completion, _clock) = harness(
                &Fixture::default(),
                vec![Reply::Verdict {
                    content: "{\"tier\": \"COMPLEX\"}",
                    cost: None,
                }],
            );
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            let classification = classified(&outcome);
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Complex));
            assert_eq!(classification.score, None);
            assert_eq!(classification.signals, vec!["llm-classifier:COMPLEX"]);
            assert_eq!(classification.cause, RoutingDecisionCause::LlmClassifier);
            let call = completion.last_call();
            assert_eq!(call.model, "judge-model");
            assert_eq!(call.timeout, Duration::from_millis(100));
            assert_eq!(call.messages.len(), 2);
            assert_eq!(call.messages[0].role, Role::System);
            assert_eq!(call.messages[1].role, Role::User);
            assert_eq!(call.response_format.kind, "json_schema");
            assert_eq!(
                call.metadata.get("internal_call_origin"),
                Some(&Json::Text("autorouter_classifier".to_owned()))
            );
            let proxy = object(&call.proxy_server_request);
            assert_eq!(proxy.get("originating_request_masked"), Some(&Json::Null));
            let body = object(proxy.get("body").expect("the classifier body"));
            assert_eq!(
                body.get("model"),
                Some(&Json::Text("judge-model".to_owned()))
            );
        }
        Behavior::CostLandsOnTheCaller => {
            let (service, _completion, _clock) = harness(
                &Fixture::default(),
                vec![Reply::Verdict {
                    content: "{\"tier\": \"SIMPLE\"}",
                    cost: Some("0.0012"),
                }],
            );
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                outcome.classifier_cost(),
                Some("0.0012".parse::<Decimal>().unwrap())
            );
        }
        Behavior::RedactedAttribution => {
            let (service, completion, _clock) = harness(
                &Fixture::default(),
                vec![Reply::Verdict {
                    content: "{\"tier\": \"COMPLEX\"}",
                    cost: None,
                }],
            );
            let kwargs = attribution_kwargs();
            let outcome = service
                .classify(&request("api", &[], Some(&kwargs)))
                .await
                .unwrap();
            assert_eq!(classified(&outcome).classifier_cost, None);
            let call = completion.last_call();
            assert!(
                !call
                    .metadata
                    .contains_key("user_api_key_budget_reservation")
            );
            assert_eq!(
                call.metadata.get("internal_call_origin"),
                Some(&Json::Text("autorouter_classifier".to_owned()))
            );
            assert_eq!(
                call.session.get("litellm_session_id"),
                Some(&Json::Text("session-7".to_owned()))
            );
            assert_eq!(call.turn_off_message_logging, Some(true));
            let proxy = object(&call.proxy_server_request);
            let masked = object(
                proxy
                    .get("originating_request_masked")
                    .expect("a masked request"),
            );
            assert_eq!(
                masked.get("api_key"),
                Some(&Json::Text("REDACTED".to_owned()))
            );
            assert_eq!(masked.get("model"), Some(&Json::Text("gpt-4o".to_owned())));
            let body = object(proxy.get("body").expect("the classifier body"));
            assert_eq!(
                body.get("model"),
                Some(&Json::Text("judge-model".to_owned()))
            );
        }
        Behavior::HeuristicFirstShortCircuit => {
            let fixture = Fixture {
                kind: section::ClassifierType::HeuristicFirst,
                simple_weight: 1.0,
                code_weight: 0.0,
                threshold: Some("MEDIUM"),
                ..Fixture::default()
            };
            let (service, completion, _clock) = harness(&fixture, Vec::new());
            let outcome = service
                .classify(&request("hello", &[], None))
                .await
                .unwrap();
            let classification = classified(&outcome);
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::HeuristicFirstShortCircuit
            );
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Simple));
            assert_eq!(classification.score, Some(-1.0));
            assert_eq!(completion.call_count(), 0);
        }
        Behavior::HeuristicFirstNeedsSignal => {
            let fixture = Fixture {
                kind: section::ClassifierType::HeuristicFirst,
                threshold: Some("COMPLEX"),
                ..Fixture::default()
            };
            let (service, completion, _clock) = harness(
                &fixture,
                vec![Reply::Verdict {
                    content: "{\"tier\": \"SIMPLE\"}",
                    cost: None,
                }],
            );
            let outcome = service
                .classify(&request(NEUTRAL, &[], None))
                .await
                .unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 1);
        }
        Behavior::HeuristicFirstAboveThreshold => {
            let fixture = Fixture {
                kind: section::ClassifierType::HeuristicFirst,
                code_weight: 0.3,
                threshold: Some("SIMPLE"),
                ..Fixture::default()
            };
            let (service, completion, _clock) = harness(
                &fixture,
                vec![Reply::Verdict {
                    content: "{\"tier\": \"MEDIUM\"}",
                    cost: None,
                }],
            );
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 1);
        }
        Behavior::HybridShortCircuit => {
            let fixture = Fixture {
                kind: section::ClassifierType::Hybrid,
                margin: Some(0.05),
                ..Fixture::default()
            };
            let (service, completion, _clock) = harness(&fixture, Vec::new());
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::HybridShortCircuit
            );
            assert_eq!(completion.call_count(), 0);
        }
        Behavior::HybridNearBoundaryCallsLlm => {
            let fixture = Fixture {
                kind: section::ClassifierType::Hybrid,
                margin: Some(0.1),
                ..Fixture::default()
            };
            let (service, completion, _clock) = harness(
                &fixture,
                vec![Reply::Verdict {
                    content: "{\"tier\": \"COMPLEX\"}",
                    cost: None,
                }],
            );
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 1);
        }
        Behavior::InlineImageForcesLlm => {
            let fixture = Fixture {
                kind: section::ClassifierType::HeuristicFirst,
                simple_weight: 1.0,
                code_weight: 0.0,
                threshold: Some("MEDIUM"),
                vision: true,
                vision_supported: true,
                ..Fixture::default()
            };
            let (service, completion, _clock) = harness(
                &fixture,
                vec![Reply::Verdict {
                    content: "{\"tier\": \"COMPLEX\"}",
                    cost: None,
                }],
            );
            let messages = [image_message("data:image/png;base64,AAAA")];
            let outcome = service
                .classify(&request("hello", &messages, None))
                .await
                .unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 1);
            let call = completion.last_call();
            match call.messages[1].content.as_ref() {
                Some(MessageContent::Parts(parts)) => {
                    assert_eq!(parts[1].kind, "image_url");
                }
                Some(MessageContent::Text(_)) | None => {
                    panic!("the classifier user turn should carry the image")
                }
            }
        }
        Behavior::RemoteImageDoesNotForce => {
            let fixture = Fixture {
                kind: section::ClassifierType::HeuristicFirst,
                simple_weight: 1.0,
                code_weight: 0.0,
                threshold: Some("MEDIUM"),
                vision: true,
                vision_supported: true,
                ..Fixture::default()
            };
            let (service, completion, _clock) = harness(&fixture, Vec::new());
            let messages = [image_message("https://example.com/screenshot.png")];
            let outcome = service
                .classify(&request("hello", &messages, None))
                .await
                .unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::HeuristicFirstShortCircuit
            );
            assert_eq!(completion.call_count(), 0);
        }
        Behavior::FailedCallsFallBackToScorer => {
            let (service, completion, _clock) = harness(&Fixture::default(), vec![Reply::Failed]);
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            let classification = classified(&outcome);
            assert_eq!(classification.cause, RoutingDecisionCause::HeuristicScorer);
            assert_eq!(classification.score, Some(0.5));
            assert!(classification.signals.contains(&"code (api)".to_owned()));
            assert_eq!(classification.classifier_cost, None);
            assert_eq!(completion.call_count(), 1);
        }
        Behavior::TimeoutOpensCircuitAndWarns => {
            let (service, completion, _clock) = harness(&Fixture::default(), vec![Reply::Timeout]);
            let first = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&first).cause,
                RoutingDecisionCause::HeuristicScorer
            );
            let second = service.classify(&request("api", &[], None)).await.unwrap();
            let classification = classified(&second);
            assert_eq!(classification.cause, RoutingDecisionCause::HeuristicScorer);
            assert!(
                classification
                    .signals
                    .contains(&"classifier-circuit-open".to_owned())
            );
            assert_eq!(completion.call_count(), 1);
        }
        Behavior::DefaultModelFallbackKeepsWarning => {
            let fixture = Fixture {
                fallback: section::ClassifierFallback::DefaultModel,
                ..Fixture::default()
            };
            let (service, _completion, _clock) = harness(&fixture, vec![Reply::Timeout]);
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                outcome,
                ClassifierOutcome::DefaultModelFallback { signal: None }
            );
        }
        Behavior::CustomFallbackTierWins => {
            let fixture = Fixture {
                fallback_tier: Some("PREMIUM"),
                ..Fixture::default()
            };
            let (service, _completion, _clock) = harness(&fixture, vec![Reply::Failed]);
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            let classification = classified(&outcome);
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::ClassifierFallback
            );
            assert_eq!(classification.tier, Tier::Named("PREMIUM".to_owned()));
            assert_eq!(
                classification.signals,
                vec!["classifier-fallback:PREMIUM".to_owned()]
            );
        }
        Behavior::HeuristicKindSkipsClassifier => {
            let fixture = Fixture {
                kind: section::ClassifierType::Heuristic,
                ..Fixture::default()
            };
            let (service, completion, _clock) = harness(&fixture, Vec::new());
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::HeuristicScorer
            );
            assert_eq!(completion.call_count(), 0);
        }
    }
}

#[derive(Clone, Copy)]
enum Boundary {
    ThresholdEqualShortCircuits,
    ThresholdBelowCallsLlm,
    HybridExactlyOnBoundary,
    HybridExactlyAtMargin,
    HybridJustOutsideMargin,
    NoSignalNeverShortCircuits,
    CircuitAllowsNonTimeoutWhileClosed,
    CircuitOpensOnTimeout,
    CooldownBoundary,
    HalfOpenSingleCall,
    HalfOpenSuccessCloses,
    HalfOpenFailureReopens,
    StalePermitCannotClose,
    CancellationPropagates,
    CancellationKeepsClosedCircuit,
    CancelledProbeReopensHalfOpen,
    DroppedCallRecordsFailure,
}

#[rstest]
#[case::threshold_equal_short_circuits(Boundary::ThresholdEqualShortCircuits)]
#[case::threshold_below_calls_llm(Boundary::ThresholdBelowCallsLlm)]
#[case::hybrid_exactly_on_boundary(Boundary::HybridExactlyOnBoundary)]
#[case::hybrid_exactly_at_margin(Boundary::HybridExactlyAtMargin)]
#[case::hybrid_just_outside_margin(Boundary::HybridJustOutsideMargin)]
#[case::no_signal_never_short_circuits(Boundary::NoSignalNeverShortCircuits)]
#[case::circuit_allows_non_timeout_while_closed(Boundary::CircuitAllowsNonTimeoutWhileClosed)]
#[case::circuit_opens_on_timeout(Boundary::CircuitOpensOnTimeout)]
#[case::cooldown_boundary(Boundary::CooldownBoundary)]
#[case::half_open_single_call(Boundary::HalfOpenSingleCall)]
#[case::half_open_success_closes(Boundary::HalfOpenSuccessCloses)]
#[case::half_open_failure_reopens(Boundary::HalfOpenFailureReopens)]
#[case::stale_permit_cannot_close(Boundary::StalePermitCannotClose)]
#[case::cancellation_propagates(Boundary::CancellationPropagates)]
#[case::cancellation_keeps_closed_circuit(Boundary::CancellationKeepsClosedCircuit)]
#[case::cancelled_probe_reopens_half_open(Boundary::CancelledProbeReopensHalfOpen)]
#[case::dropped_call_records_failure(Boundary::DroppedCallRecordsFailure)]
#[tokio::test]
async fn llm_classifier_boundaries(#[case] boundary: Boundary) {
    match boundary {
        Boundary::ThresholdEqualShortCircuits => {
            let fixture = Fixture {
                kind: section::ClassifierType::HeuristicFirst,
                simple_weight: 1.0,
                code_weight: 0.0,
                threshold: Some("SIMPLE"),
                ..Fixture::default()
            };
            let (service, completion, _clock) = harness(&fixture, Vec::new());
            let outcome = service
                .classify(&request("hello", &[], None))
                .await
                .unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::HeuristicFirstShortCircuit
            );
            assert_eq!(completion.call_count(), 0);
        }
        Boundary::ThresholdBelowCallsLlm => {
            let fixture = Fixture {
                kind: section::ClassifierType::HeuristicFirst,
                code_weight: 0.3,
                threshold: Some("SIMPLE"),
                ..Fixture::default()
            };
            let (service, completion, _clock) = harness(
                &fixture,
                vec![Reply::Verdict {
                    content: "{\"tier\": \"MEDIUM\"}",
                    cost: None,
                }],
            );
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 1);
        }
        Boundary::HybridExactlyOnBoundary => {
            let fixture = Fixture {
                kind: section::ClassifierType::Hybrid,
                code_weight: 0.5,
                boundaries: Some([0.25, 0.9, 1.5]),
                margin: Some(0.1),
                ..Fixture::default()
            };
            let (service, completion, _clock) = harness(
                &fixture,
                vec![Reply::Verdict {
                    content: "{\"tier\": \"MEDIUM\"}",
                    cost: None,
                }],
            );
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(classified(&outcome).score, None);
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 1);
        }
        Boundary::HybridExactlyAtMargin => {
            let fixture = Fixture {
                kind: section::ClassifierType::Hybrid,
                code_weight: 0.7,
                boundaries: Some([0.25, 0.9, 1.5]),
                margin: Some(0.1),
                ..Fixture::default()
            };
            let (service, completion, _clock) = harness(
                &fixture,
                vec![Reply::Verdict {
                    content: "{\"tier\": \"MEDIUM\"}",
                    cost: None,
                }],
            );
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 1);
        }
        Boundary::HybridJustOutsideMargin => {
            let fixture = Fixture {
                kind: section::ClassifierType::Hybrid,
                code_weight: 0.8,
                boundaries: Some([0.25, 0.9, 1.5]),
                margin: Some(0.1),
                ..Fixture::default()
            };
            let (service, completion, _clock) = harness(&fixture, Vec::new());
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            let classification = classified(&outcome);
            assert_eq!(classification.score, Some(0.4));
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::HybridShortCircuit
            );
            assert_eq!(completion.call_count(), 0);
        }
        Boundary::NoSignalNeverShortCircuits => {
            let fixture = Fixture {
                kind: section::ClassifierType::Hybrid,
                code_weight: 0.0,
                simple_weight: 0.0,
                margin: Some(1.0),
                ..Fixture::default()
            };
            let (service, completion, _clock) = harness(
                &fixture,
                vec![Reply::Verdict {
                    content: "{\"tier\": \"SIMPLE\"}",
                    cost: None,
                }],
            );
            let outcome = service
                .classify(&request(NEUTRAL, &[], None))
                .await
                .unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 1);
        }
        Boundary::CircuitAllowsNonTimeoutWhileClosed => {
            let clock = Arc::new(AtomicU64::new(0));
            let circuit = ClassifierCircuit::new(30.0, clock_fn(Arc::clone(&clock)));
            assert_eq!(circuit.acquire_permit(), Some(0));
            circuit.record_failure(0, false);
            assert_eq!(circuit.acquire_permit(), Some(0));
        }
        Boundary::CircuitOpensOnTimeout => {
            let clock = Arc::new(AtomicU64::new(0));
            let circuit = ClassifierCircuit::new(30.0, clock_fn(Arc::clone(&clock)));
            assert_eq!(circuit.acquire_permit(), Some(0));
            circuit.record_failure(0, true);
            assert_eq!(circuit.acquire_permit(), None);
        }
        Boundary::CooldownBoundary => {
            let clock = Arc::new(AtomicU64::new(0));
            let circuit = ClassifierCircuit::new(30.0, clock_fn(Arc::clone(&clock)));
            assert_eq!(circuit.acquire_permit(), Some(0));
            circuit.record_failure(0, true);
            clock.store(29_999, Ordering::SeqCst);
            assert_eq!(circuit.acquire_permit(), None);
            clock.store(30_000, Ordering::SeqCst);
            assert_eq!(circuit.acquire_permit(), Some(1));
        }
        Boundary::HalfOpenSingleCall => {
            let clock = Arc::new(AtomicU64::new(0));
            let circuit = ClassifierCircuit::new(30.0, clock_fn(Arc::clone(&clock)));
            assert_eq!(circuit.acquire_permit(), Some(0));
            circuit.record_failure(0, true);
            clock.store(30_000, Ordering::SeqCst);
            assert_eq!(circuit.acquire_permit(), Some(1));
            assert_eq!(circuit.acquire_permit(), None);
        }
        Boundary::HalfOpenSuccessCloses => {
            let clock = Arc::new(AtomicU64::new(0));
            let circuit = ClassifierCircuit::new(30.0, clock_fn(Arc::clone(&clock)));
            assert_eq!(circuit.acquire_permit(), Some(0));
            circuit.record_failure(0, true);
            clock.store(30_000, Ordering::SeqCst);
            assert_eq!(circuit.acquire_permit(), Some(1));
            circuit.record_success(1);
            assert_eq!(circuit.acquire_permit(), Some(1));
        }
        Boundary::HalfOpenFailureReopens => {
            let clock = Arc::new(AtomicU64::new(0));
            let circuit = ClassifierCircuit::new(30.0, clock_fn(Arc::clone(&clock)));
            assert_eq!(circuit.acquire_permit(), Some(0));
            circuit.record_failure(0, true);
            clock.store(30_000, Ordering::SeqCst);
            assert_eq!(circuit.acquire_permit(), Some(1));
            circuit.record_failure(1, false);
            assert_eq!(circuit.acquire_permit(), None);
            clock.store(60_000, Ordering::SeqCst);
            assert_eq!(circuit.acquire_permit(), Some(2));
        }
        Boundary::StalePermitCannotClose => {
            let clock = Arc::new(AtomicU64::new(0));
            let circuit = ClassifierCircuit::new(30.0, clock_fn(Arc::clone(&clock)));
            assert_eq!(circuit.acquire_permit(), Some(0));
            circuit.record_failure(0, true);
            circuit.record_success(0);
            circuit.record_failure(0, false);
            clock.store(30_000, Ordering::SeqCst);
            assert_eq!(circuit.acquire_permit(), Some(1));
        }
        Boundary::CancellationPropagates => {
            let (service, _completion, _clock) =
                harness(&Fixture::default(), vec![Reply::Cancelled]);
            let error = service
                .classify(&request("api", &[], None))
                .await
                .unwrap_err();
            assert!(matches!(error, ClassifierError::Cancelled));
        }
        Boundary::CancellationKeepsClosedCircuit => {
            let (service, completion, _clock) = harness(
                &Fixture::default(),
                vec![
                    Reply::Cancelled,
                    Reply::Verdict {
                        content: "{\"tier\": \"COMPLEX\"}",
                        cost: None,
                    },
                ],
            );
            let error = service
                .classify(&request("api", &[], None))
                .await
                .unwrap_err();
            assert!(matches!(error, ClassifierError::Cancelled));
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 2);
        }
        Boundary::CancelledProbeReopensHalfOpen => {
            let (service, completion, clock) =
                harness(&Fixture::default(), vec![Reply::Timeout, Reply::Cancelled]);
            let first = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&first).cause,
                RoutingDecisionCause::HeuristicScorer
            );
            clock.store(30_000, Ordering::SeqCst);
            let error = service
                .classify(&request("api", &[], None))
                .await
                .unwrap_err();
            assert!(matches!(error, ClassifierError::Cancelled));
            let denied = service.classify(&request("api", &[], None)).await.unwrap();
            assert!(
                classified(&denied)
                    .signals
                    .contains(&"classifier-circuit-open".to_owned())
            );
            assert_eq!(completion.call_count(), 2);
        }
        Boundary::DroppedCallRecordsFailure => {
            let fixture = Fixture {
                timeout_ms: 5000,
                ..Fixture::default()
            };
            let (service, completion, _clock) = harness(
                &fixture,
                vec![
                    Reply::Slow,
                    Reply::Verdict {
                        content: "{\"tier\": \"COMPLEX\"}",
                        cost: None,
                    },
                ],
            );
            let request_value = request("api", &[], None);
            let dropped = timeout(Duration::from_millis(5), service.classify(&request_value)).await;
            assert!(dropped.is_err());
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 2);
        }
    }
}
