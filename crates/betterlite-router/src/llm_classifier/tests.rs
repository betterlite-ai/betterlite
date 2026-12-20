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
use tokio::time::sleep;

use crate::classifier_context::native::ReasoningOverride;
use crate::classifier_context::settings::ContextSettings;
use crate::classifier_verdict::call::RequestKwargs;
use crate::complexity_scoring::classify::Scorer;
use crate::complexity_scoring::config as scoring_config;
use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::tier_definitions::model::{TierDefinition, TierSet};

use super::call::{ClassifierCall, ClassifierCallError, ClassifierCompletion, ClassifierReply};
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
                sleep(Duration::from_secs(60)).await;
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
    vision: Option<usize>,
    fallback_tier: Option<String>,
    model: Option<&'static str>,
    cooldown: Option<f64>,
    system_prompt: Option<&'static str>,
    rubric: Option<section::Rubric>,
    effort: Option<section::ReasoningEffort>,
    timeout_ms: i64,
}

impl Fixture {
    fn new(kind: section::ClassifierType) -> Self {
        Self {
            kind,
            fallback: section::ClassifierFallback::Heuristic,
            code_weight: 1.0,
            simple_weight: 0.0,
            boundaries: None,
            threshold: None,
            margin: None,
            vision: None,
            fallback_tier: None,
            model: Some("judge-model"),
            cooldown: Some(section::DEFAULT_COOLDOWN_SECONDS),
            system_prompt: None,
            rubric: None,
            effort: None,
            timeout_ms: section::DEFAULT_TIMEOUT_MS,
        }
    }

    fn with_weights(mut self, code_weight: f64, simple_weight: f64) -> Self {
        self.code_weight = code_weight;
        self.simple_weight = simple_weight;
        self
    }

    fn with_boundaries(mut self, boundaries: [f64; 3], margin: f64) -> Self {
        self.boundaries = Some(boundaries);
        self.margin = Some(margin);
        self
    }

    fn with_threshold(mut self, threshold: &'static str) -> Self {
        self.threshold = Some(threshold);
        self
    }

    fn with_margin(mut self, margin: f64) -> Self {
        self.margin = Some(margin);
        self
    }

    fn with_vision(mut self) -> Self {
        self.vision = Some(1);
        self
    }

    fn with_fallback(mut self, fallback: section::ClassifierFallback) -> Self {
        self.fallback = fallback;
        self
    }

    fn with_fallback_tier(mut self, tier: &str) -> Self {
        self.fallback_tier = Some(tier.to_owned());
        self
    }

    fn with_llm_config(mut self, configured: bool) -> Self {
        self.model = configured.then_some("judge-model");
        self
    }

    fn with_breaker(mut self, breaker: bool) -> Self {
        self.cooldown = breaker.then_some(section::DEFAULT_COOLDOWN_SECONDS);
        self
    }

    fn with_system_prompt(mut self, prompt: &'static str) -> Self {
        self.system_prompt = Some(prompt);
        self
    }

    fn with_rubric(mut self, rubric: section::Rubric) -> Self {
        self.rubric = Some(rubric);
        self
    }

    fn with_reasoning_effort(mut self, effort: section::ReasoningEffort) -> Self {
        self.effort = Some(effort);
        self
    }

    fn with_timeout(mut self, timeout_ms: i64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }
}

fn fixture(spec: &Fixture) -> (Settings, Scorer) {
    let scoring = scoring_config::Config::resolve(&scoring_input(spec))
        .expect("the fixture scoring config resolves");
    let boundaries = scoring.tier_boundaries;
    let scorer = Scorer::new(scoring).expect("the fixture scorer compiles");
    let tiers = build_tiers(spec.fallback_tier.as_deref());
    let settings = Settings::resolve(&SettingsInputs {
        classifier: &classifier_config(spec),
        tiers: &tiers,
        boundaries,
        heuristic_first_max_tier: spec.threshold,
        hybrid_boundary_margin: spec.margin,
        classification_prompt: None,
        classification_examples: None,
        context: ContextSettings::default(),
        model_declares_vision_support: spec.vision.is_some(),
    })
    .expect("the fixture classifier settings resolve");
    (settings, scorer)
}

fn scoring_input(spec: &Fixture) -> scoring_section::Config {
    let weights = BTreeMap::from([
        ("codePresence".to_owned(), spec.code_weight),
        ("simpleIndicators".to_owned(), spec.simple_weight),
    ]);
    scoring_section::Config {
        tier_models: None,
        complexity_thresholds: None,
        dimension_weights: Some(weights),
        tier_boundaries: spec.boundaries.map(|edges| {
            BTreeMap::from([
                ("simple_medium".to_owned(), edges[0]),
                ("medium_complex".to_owned(), edges[1]),
                ("complex_reasoning".to_owned(), edges[2]),
            ])
        }),
        reasoning_override_min_score: None,
        code_keywords: Some(vec!["api".to_owned()]),
        reasoning_keywords: None,
        technical_keywords: None,
        custom_technical_keywords: None,
        simple_keywords: Some(vec!["hello".to_owned()]),
        default_model: None,
    }
}

fn classifier_config(spec: &Fixture) -> section::Config {
    section::Config {
        classifier_type: spec.kind,
        classifier_llm_config: spec.model.map(|model| llm_config(spec, model)),
        classifier_fallback: spec.fallback,
    }
}

fn llm_config(spec: &Fixture, model: &str) -> section::LlmConfig {
    section::LlmConfig {
        model: model.to_owned(),
        vision: vision_config(spec),
        reasoning_effort: spec.effort,
        timeout_ms: spec.timeout_ms,
        circuit_breaker_enabled: spec.cooldown.is_some(),
        cooldown_seconds: spec.cooldown.unwrap_or(section::DEFAULT_COOLDOWN_SECONDS),
        classification_rubric: spec.rubric,
        system_prompt: spec.system_prompt.map(str::to_owned),
    }
}

fn vision_config(spec: &Fixture) -> section::VisionConfig {
    section::VisionConfig {
        enabled: spec.vision.is_some(),
        max_images: spec.vision.unwrap_or(1),
    }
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
        f64::from(u32::try_from(millis).unwrap_or(u32::MAX)).mul_add(0.001_f64, 0.0_f64)
    })
}

fn harness(
    spec: &Fixture,
    replies: Vec<Reply>,
) -> (ClassifierService, Arc<ScriptedCompletion>, Arc<AtomicU64>) {
    let (settings, scorer) = fixture(spec);
    let completion = Arc::new(ScriptedCompletion::new(replies));
    let clock = Arc::new(AtomicU64::new(0));
    let service = ClassifierService::new(
        settings,
        scorer,
        Arc::<ScriptedCompletion>::clone(&completion),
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
        encrypted_task: None,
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
    HeuristicFirstWithoutLlmScoresLocally,
    HybridShortCircuit,
    HybridNearBoundaryCallsLlm,
    HybridWithoutLlmScoresLocally,
    InlineImageForcesLlm,
    RemoteImageDoesNotForce,
    FailedCallsFallBackToScorer,
    TimeoutOpensCircuitAndWarns,
    DefaultModelFallbackKeepsWarning,
    CustomFallbackTierWins,
    HeuristicKindSkipsClassifier,
    BreakerDisabledStillCallsLlm,
    ReasoningEffortReachesProvider,
    EncryptedTaskUsesResponses,
    UnknownTierFallsBack,
    NonJsonVerdictFallsBack,
    ProviderFailureKeepsCircuitClosed,
    FallbackTierKeepsCircuitWarning,
    DefaultModelFallbackKeepsCircuitWarning,
}

#[rstest]
#[case::llm_success(Behavior::LlmSuccess)]
#[case::cost_lands_on_the_caller(Behavior::CostLandsOnTheCaller)]
#[case::redacted_attribution(Behavior::RedactedAttribution)]
#[case::heuristic_first_short_circuit(Behavior::HeuristicFirstShortCircuit)]
#[case::heuristic_first_needs_signal(Behavior::HeuristicFirstNeedsSignal)]
#[case::heuristic_first_above_threshold(Behavior::HeuristicFirstAboveThreshold)]
#[case::heuristic_first_without_llm_scores_locally(Behavior::HeuristicFirstWithoutLlmScoresLocally)]
#[case::hybrid_short_circuit(Behavior::HybridShortCircuit)]
#[case::hybrid_near_boundary_calls_llm(Behavior::HybridNearBoundaryCallsLlm)]
#[case::hybrid_without_llm_scores_locally(Behavior::HybridWithoutLlmScoresLocally)]
#[case::inline_image_forces_llm(Behavior::InlineImageForcesLlm)]
#[case::remote_image_does_not_force(Behavior::RemoteImageDoesNotForce)]
#[case::failed_calls_fall_back_to_scorer(Behavior::FailedCallsFallBackToScorer)]
#[case::timeout_opens_circuit_and_warns(Behavior::TimeoutOpensCircuitAndWarns)]
#[case::default_model_fallback_keeps_warning(Behavior::DefaultModelFallbackKeepsWarning)]
#[case::custom_fallback_tier_wins(Behavior::CustomFallbackTierWins)]
#[case::heuristic_kind_skips_classifier(Behavior::HeuristicKindSkipsClassifier)]
#[case::breaker_disabled_still_calls_llm(Behavior::BreakerDisabledStillCallsLlm)]
#[case::reasoning_effort_reaches_provider(Behavior::ReasoningEffortReachesProvider)]
#[case::encrypted_task_uses_responses(Behavior::EncryptedTaskUsesResponses)]
#[case::unknown_tier_falls_back(Behavior::UnknownTierFallsBack)]
#[case::non_json_verdict_falls_back(Behavior::NonJsonVerdictFallsBack)]
#[case::provider_failure_keeps_circuit_closed(Behavior::ProviderFailureKeepsCircuitClosed)]
#[case::fallback_tier_keeps_circuit_warning(Behavior::FallbackTierKeepsCircuitWarning)]
#[case::default_model_fallback_keeps_circuit_warning(
    Behavior::DefaultModelFallbackKeepsCircuitWarning
)]
#[tokio::test]
async fn llm_classifier_behaviors(#[case] behavior: Behavior) {
    match behavior {
        Behavior::LlmSuccess => {
            let (service, completion, _clock) = harness(
                &Fixture::new(section::ClassifierType::Llm),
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
            let expected_timeout =
                Duration::from_millis(u64::try_from(section::DEFAULT_TIMEOUT_MS).unwrap_or(0));
            assert_eq!(call.timeout, expected_timeout);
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
            let model = body.get("model");
            assert_eq!(model, Some(&Json::Text("judge-model".to_owned())));
        }
        Behavior::CostLandsOnTheCaller => {
            let (service, _completion, _clock) = harness(
                &Fixture::new(section::ClassifierType::Llm),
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
                &Fixture::new(section::ClassifierType::Llm),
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
                call.metadata.get("user_api_key"),
                Some(&Json::Text("sk-caller-key".to_owned()))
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
            let model = body.get("model");
            assert_eq!(model, Some(&Json::Text("judge-model".to_owned())));
        }
        Behavior::HeuristicFirstShortCircuit => {
            let fixture = Fixture::new(section::ClassifierType::HeuristicFirst)
                .with_weights(0.0, 1.0)
                .with_threshold("MEDIUM");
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
            assert_eq!(classification.score, Some(-1.0_f64));
            assert_eq!(completion.call_count(), 0);
        }
        Behavior::HeuristicFirstNeedsSignal => {
            let fixture =
                Fixture::new(section::ClassifierType::HeuristicFirst).with_threshold("COMPLEX");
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
            let fixture = Fixture::new(section::ClassifierType::HeuristicFirst)
                .with_weights(0.3, 0.0)
                .with_threshold("SIMPLE");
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
        Behavior::HeuristicFirstWithoutLlmScoresLocally => {
            let fixture = Fixture::new(section::ClassifierType::HeuristicFirst)
                .with_weights(0.0, 1.0)
                .with_threshold("MEDIUM")
                .with_llm_config(false);
            let (service, completion, _clock) = harness(&fixture, Vec::new());
            let outcome = service
                .classify(&request("hello", &[], None))
                .await
                .unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::HeuristicScorer
            );
            assert_eq!(completion.call_count(), 0);
        }
        Behavior::HybridShortCircuit => {
            let fixture = Fixture::new(section::ClassifierType::Hybrid).with_margin(0.05);
            let (service, completion, _clock) = harness(&fixture, Vec::new());
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::HybridShortCircuit
            );
            assert_eq!(completion.call_count(), 0);
        }
        Behavior::HybridNearBoundaryCallsLlm => {
            let fixture = Fixture::new(section::ClassifierType::Hybrid).with_margin(0.1);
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
        Behavior::HybridWithoutLlmScoresLocally => {
            let fixture = Fixture::new(section::ClassifierType::Hybrid)
                .with_margin(0.05)
                .with_llm_config(false);
            let (service, completion, _clock) = harness(&fixture, Vec::new());
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::HeuristicScorer
            );
            assert_eq!(completion.call_count(), 0);
        }
        Behavior::InlineImageForcesLlm => {
            let fixture = Fixture::new(section::ClassifierType::HeuristicFirst)
                .with_weights(0.0, 1.0)
                .with_threshold("MEDIUM")
                .with_vision();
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
            let fixture = Fixture::new(section::ClassifierType::HeuristicFirst)
                .with_weights(0.0, 1.0)
                .with_threshold("MEDIUM")
                .with_vision();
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
            let (service, completion, _clock) = harness(
                &Fixture::new(section::ClassifierType::Llm),
                vec![Reply::Failed],
            );
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            let classification = classified(&outcome);
            assert_eq!(classification.cause, RoutingDecisionCause::HeuristicScorer);
            assert_eq!(classification.score, Some(0.5_f64));
            assert!(classification.signals.contains(&"code (api)".to_owned()));
            assert_eq!(classification.classifier_cost, None);
            assert_eq!(completion.call_count(), 1);
        }
        Behavior::TimeoutOpensCircuitAndWarns => {
            let (service, completion, _clock) = harness(
                &Fixture::new(section::ClassifierType::Llm),
                vec![Reply::Timeout],
            );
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
            let fixture = Fixture::new(section::ClassifierType::Llm)
                .with_fallback(section::ClassifierFallback::DefaultModel);
            let (service, _completion, _clock) = harness(&fixture, vec![Reply::Timeout]);
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                outcome,
                ClassifierOutcome::DefaultModelFallback { signal: None }
            );
        }
        Behavior::CustomFallbackTierWins => {
            let fixture = Fixture::new(section::ClassifierType::Llm).with_fallback_tier("PREMIUM");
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
            let fixture = Fixture::new(section::ClassifierType::Heuristic);
            let (service, completion, _clock) = harness(&fixture, Vec::new());
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::HeuristicScorer
            );
            assert_eq!(completion.call_count(), 0);
        }
        Behavior::BreakerDisabledStillCallsLlm => {
            let fixture = Fixture::new(section::ClassifierType::Llm).with_breaker(false);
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
        Behavior::ReasoningEffortReachesProvider => {
            let fixture = Fixture::new(section::ClassifierType::Llm)
                .with_reasoning_effort(section::ReasoningEffort::High);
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
            let call = completion.last_call();
            assert_eq!(call.reasoning_effort, Some("high".to_owned()));
            let proxy = object(&call.proxy_server_request);
            let body = object(proxy.get("body").expect("the classifier body"));
            assert_eq!(
                body.get("reasoning_effort"),
                Some(&Json::Text("high".to_owned()))
            );
        }
        Behavior::EncryptedTaskUsesResponses => {
            let (service, completion, _clock) = harness(
                &Fixture::new(section::ClassifierType::Llm)
                    .with_reasoning_effort(section::ReasoningEffort::High),
                vec![Reply::Verdict {
                    content: "{\"tier\": \"COMPLEX\"}",
                    cost: None,
                }],
            );
            let task: Json = serde_json::from_str(
                r#"{"type":"agent_message","id":"item-1","content":[{"type":"input_text","text":"hello"},{"type":"encrypted_content","encrypted_content":"blob"}]}"#,
            )
            .expect("the encrypted task");
            let request_value = ClassifierRequest {
                prompt: "",
                system_prompt: None,
                request_kwargs: None,
                messages: &[],
                markers: &[],
                encrypted_task: Some(&task),
            };
            let outcome = service.classify(&request_value).await.unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            let call = completion.last_call();
            let native = call.native.as_ref().expect("the Responses payload");
            let llm = service.settings.llm.as_ref().expect("the llm");
            assert_eq!(
                native.instructions.as_deref(),
                Some(llm.system_prompt.as_str())
            );
            assert_eq!(native.input.len(), 2);
            assert_eq!(native.input.last(), Some(&task));
            let user = object(&native.input[0]);
            assert_eq!(user.get("role"), Some(&Json::Text("user".to_owned())));
            let expected_reasoning = ReasoningOverride {
                effort: "high".to_owned(),
            };
            assert_eq!(native.reasoning, Some(expected_reasoning));
            assert!(!native.store);
            assert!(native.require_encrypted_task_support);
            assert!(native.text.is_some());
            let proxy = object(&call.proxy_server_request);
            let body = object(proxy.get("body").expect("the classifier body"));
            let model = body.get("model");
            assert_eq!(model, Some(&Json::Text("judge-model".to_owned())));
            assert_eq!(body.get("input"), Some(&Json::List(native.input.clone())));
            assert_eq!(body.get("store"), Some(&Json::Bool(false)));
            let reasoning = object(body.get("reasoning").expect("the Responses reasoning"));
            let serialized = serde_json::to_string(reasoning).unwrap();
            assert_eq!(serialized, "{\"effort\":\"high\"}");
            assert_eq!(
                body.get("_require_encrypted_task_support"),
                Some(&Json::Bool(true))
            );
            assert!(!body.contains_key("messages"));
        }
        Behavior::UnknownTierFallsBack => {
            let (service, completion, _clock) = harness(
                &Fixture::new(section::ClassifierType::Llm),
                vec![
                    Reply::Verdict {
                        content: "{\"tier\": \"BANANA\"}",
                        cost: Some("0.5"),
                    },
                    Reply::Verdict {
                        content: "{\"tier\": \"COMPLEX\"}",
                        cost: None,
                    },
                ],
            );
            let first = service.classify(&request("api", &[], None)).await.unwrap();
            let classification = classified(&first);
            assert_eq!(classification.cause, RoutingDecisionCause::HeuristicScorer);
            assert_eq!(classification.classifier_cost, None);
            let second = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&second).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 2);
        }
        Behavior::NonJsonVerdictFallsBack => {
            let (service, completion, _clock) = harness(
                &Fixture::new(section::ClassifierType::Llm),
                vec![
                    Reply::Verdict {
                        content: "not a verdict",
                        cost: Some("0.5"),
                    },
                    Reply::Verdict {
                        content: "{\"tier\": \"COMPLEX\"}",
                        cost: None,
                    },
                ],
            );
            let first = service.classify(&request("api", &[], None)).await.unwrap();
            let classification = classified(&first);
            assert_eq!(classification.cause, RoutingDecisionCause::HeuristicScorer);
            assert_eq!(classification.classifier_cost, None);
            let second = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&second).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 2);
        }
        Behavior::ProviderFailureKeepsCircuitClosed => {
            let (service, completion, _clock) = harness(
                &Fixture::new(section::ClassifierType::Llm),
                vec![
                    Reply::Failed,
                    Reply::Verdict {
                        content: "{\"tier\": \"COMPLEX\"}",
                        cost: None,
                    },
                ],
            );
            let first = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&first).cause,
                RoutingDecisionCause::HeuristicScorer
            );
            let second = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&second).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 2);
        }
        Behavior::FallbackTierKeepsCircuitWarning => {
            let fixture = Fixture::new(section::ClassifierType::Llm).with_fallback_tier("PREMIUM");
            let (service, completion, _clock) = harness(&fixture, vec![Reply::Timeout]);
            let first = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&first).signals,
                vec!["classifier-fallback:PREMIUM".to_owned()]
            );
            let second = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&second).signals,
                vec![
                    "classifier-fallback:PREMIUM".to_owned(),
                    "classifier-circuit-open".to_owned(),
                ]
            );
            assert_eq!(completion.call_count(), 1);
        }
        Behavior::DefaultModelFallbackKeepsCircuitWarning => {
            let fixture = Fixture::new(section::ClassifierType::Llm)
                .with_fallback(section::ClassifierFallback::DefaultModel);
            let (service, _completion, _clock) = harness(&fixture, vec![Reply::Timeout]);
            let first = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                first,
                ClassifierOutcome::DefaultModelFallback { signal: None }
            );
            let second = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                second,
                ClassifierOutcome::DefaultModelFallback {
                    signal: Some("classifier-circuit-open".to_owned()),
                }
            );
        }
    }
}

mod boundaries;
mod settings;
