use betterlite_config::sections::complexity_sessions as session_config;
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json;
use betterlite_prompts::response_tool_calls::structured::{MappedHandler, RouteCallTypes};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::time::Instant;

use crate::cache_cost_routing::{CacheCostRouting, PreRoutingResponse};
use crate::classifier_context::images::VisionSettings;
use crate::classifier_message_text::error::ClassifierTextError;
use crate::classifier_message_text::markers::MarkerPair;
use crate::complexity_adaptive_placement::AdaptivePlacement;
use crate::complexity_adaptive_placement::error::AdaptivePlacementError;
use crate::complexity_placement::error::TierPlacementError;
use crate::complexity_placement_gates::PlacementGates;
use crate::complexity_placement_gates::error::GateError;
use crate::complexity_sessions::error::SessionError;
use crate::complexity_sessions::ports::SessionPinCache;
use crate::complexity_turn_overrides::error::TurnOverrideError;
use crate::complexity_turn_overrides::keywords::LexicalRules;
use crate::context_placement::error::PlacementError;
use crate::routing_plugins::error::RoutingPluginError;
use crate::routing_plugins::{PluginMessages, RoutingPlugin};
use crate::semantic_router::service::CallerContext;

use serde::Serialize;
use thiserror::Error;

use crate::adaptive_classification::request_type::RequestType;
use crate::capability_classifier::decision::{DecisionError, Forecasts, JevForecast};
use crate::capability_classifier::error::CapabilityError;
use crate::capability_classifier::service::{CapabilityRequest, CapabilityService};
use crate::complexity_scoring::classify::{PromptInput, Scorer};
use crate::complexity_scoring::decision::RoutingDecisionCause as Cause;
use crate::complexity_scoring::error::ScoringError;
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::jev_classifier::service::JevClassifierService;
use crate::llm_classifier::error::ClassifierError;
use crate::llm_classifier::outcome::{Classification, ClassifierOutcome};
use crate::llm_classifier::service::{ClassifierRequest, ClassifierService};
use crate::router_predicates::JsonMap;
use crate::routing_plugins::classify::{PluginClassifier, default_model_outcome};
use crate::tier_artifact_predictor::artifact::TierNumber;
use crate::tier_artifact_predictor::predictor::TierArtifactPredictor;
use crate::tier_definitions::model::TierSet;
use crate::two_solver_classifier::service::TwoSolverService;

pub mod adaptive;
pub mod decision;
#[cfg(any(test, feature = "testing"))]
pub mod fixtures;
mod gates;
mod route;
mod session;
mod tests;
pub mod turn;

#[derive(Debug, Error)]
pub enum PipelineError {
    #[error(transparent)]
    Turn(#[from] TurnOverrideError),
    #[error(transparent)]
    Text(#[from] ClassifierTextError),
    #[error(transparent)]
    Gate(#[from] GateError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Plugin(#[from] RoutingPluginError),
    #[error(transparent)]
    Context(#[from] PlacementError),
    #[error(transparent)]
    Tier(#[from] TierPlacementError),
    #[error(transparent)]
    Adaptive(#[from] AdaptivePlacementError),

    #[error(transparent)]
    Forecast(#[from] DecisionError),
    #[error(transparent)]
    Classifier(#[from] ClassifierError),
    #[error(transparent)]
    Capability(#[from] CapabilityError),
    #[error(transparent)]
    Scoring(#[from] ScoringError),
    #[error(transparent)]
    Wire(#[from] serde_json::Error),
}

pub struct DefaultPool<'deps> {
    pub tiers: &'deps TierSet,
    pub model: Option<&'deps str>,
}

impl DefaultPool<'_> {
    fn resolve(&self, outcome: ClassifierOutcome, name: Option<&str>) -> Outcome {
        let classification = match outcome {
            ClassifierOutcome::Classified(value) => value,
            ClassifierOutcome::DefaultModelFallback { signal } => {
                default_model_outcome(self.tiers, self.model).with_signal(signal.as_deref())
            }
        };
        let model = name
            .filter(|_| classification.cause == Cause::LlmClassifier)
            .map(str::to_owned);
        Outcome {
            classification,
            model,
            forecasts: Forecasts::default(),
        }
    }
}

pub enum Classifier<'deps> {
    Heuristic(&'deps Scorer),
    HeuristicV2(&'deps TierArtifactPredictor),
    Custom(&'deps PluginClassifier<'deps>),
    Jev(&'deps JevClassifierService, DefaultPool<'deps>),
    Llm(&'deps ClassifierService, &'deps str, DefaultPool<'deps>),
    Capability(&'deps CapabilityService, &'deps str),
    LlmV2(&'deps TwoSolverService, &'deps str),
}

#[derive(Debug)]
pub struct Outcome {
    pub classification: Classification,
    pub model: Option<String>,
    pub forecasts: Forecasts,
}

impl Classifier<'_> {
    pub async fn aclassify(
        &self,
        request: &ClassifierRequest<'_>,
        messages: PluginMessages,
        metadata: JsonMap,
    ) -> Result<Outcome, PipelineError> {
        let mut forecasts = Forecasts::default();
        let mut model = None;
        let classification = match self {
            Self::Heuristic(scorer) => {
                Classification::scored(&scorer.score_and_classify(&PromptInput {
                    prompt: request.prompt,
                    system_prompt: request.system_prompt,
                })?)
            }
            Self::HeuristicV2(predictor) => predict(predictor, request.prompt, &mut forecasts)?,
            Self::Custom(service) => service.classify(request, messages, metadata).await?,
            Self::Jev(service, pool) => return jev(service, pool, request).await,
            Self::Llm(service, name, pool) => {
                return Ok(pool.resolve(service.classify(request).await?, Some(name)));
            }
            Self::Capability(service, name) => return capability(service, name, request).await,
            Self::LlmV2(service, name) => {
                let value = service.classify(request).await?;
                model = Some((*name).to_owned());
                forecasts.llm_v2_forecast = value.forecast;
                Classification {
                    tier: value.tier,
                    cause: value.cause,
                    signals: value.signals,
                    score: None,
                    classifier_cost: value.classifier_cost,
                }
            }
        };
        Ok(Outcome {
            classification,
            model,
            forecasts,
        })
    }
}

async fn jev(
    service: &JevClassifierService,
    pool: &DefaultPool<'_>,
    request: &ClassifierRequest<'_>,
) -> Result<Outcome, PipelineError> {
    let result = service.classify(request).await?;
    let mut answer = pool.resolve(result.outcome, None);
    if let Some(verdict) = result.verdict {
        answer.forecasts.jev_verdict = Some(JevForecast {
            confidence: verdict.confidence,
            probabilities: verdict.probabilities.into_iter().collect(),
        });
        answer.model = Some(format!("typesafe/{}", verdict.model));
    }
    Ok(answer)
}

async fn capability(
    service: &CapabilityService,
    name: &str,
    request: &ClassifierRequest<'_>,
) -> Result<Outcome, PipelineError> {
    let value = service
        .classify(&CapabilityRequest {
            prompt: request.prompt,
            request_kwargs: request.request_kwargs,
            messages: request.messages,
            markers: request.markers,
            encrypted_task: request.encrypted_task,
        })
        .await?;

    let model = value.forecast.as_ref().map(|_| name.to_owned());
    let forecasts = Forecasts {
        capability_forecast: value.forecast,
        jev_verdict: None,
        llm_v2_forecast: None,
        heuristic_v2_forecast: None,
    };
    let classification = Classification {
        tier: value.tier,
        cause: value.cause,
        signals: value.signals,
        score: None,
        classifier_cost: value.classifier_cost,
    };
    Ok(Outcome {
        classification,
        model,
        forecasts,
    })
}

#[derive(Serialize)]
struct Prediction {
    probabilities: BTreeMap<&'static str, f64>,
    threshold: f64,
    request_type: RequestType,
    predicted_tier: ComplexityTier,
}

fn predict(
    predictor: &TierArtifactPredictor,
    prompt: &str,
    forecasts: &mut Forecasts,
) -> Result<Classification, PipelineError> {
    let value = predictor.classify(prompt);
    let forecast = value.forecast;
    let probabilities = TierNumber::ALL
        .map(|tier| tier.built_in().name())
        .into_iter()
        .zip(forecast.probabilities)
        .collect::<BTreeMap<_, _>>();

    let payload = Prediction {
        probabilities,
        threshold: forecast.threshold,
        request_type: forecast.request_type,
        predicted_tier: forecast.predicted_tier,
    };
    forecasts.heuristic_v2_forecast = Some(serde_json::from_value(serde_json::to_value(payload)?)?);
    Ok(Classification {
        tier: value.tier,
        signals: value.signals,
        cause: value.cause,
        score: value.score,
        classifier_cost: None,
    })
}

pub(crate) trait SessionTurn {
    fn escalate(&self, tier: &Tier) -> Result<Tier, TurnOverrideError>;
    fn markers(&self, kwargs: &JsonMap) -> Vec<MarkerPair<'_>>;
}

#[derive(Debug, PartialEq, Eq)]
pub struct ComplexityDecision {
    pub original_model: String,
    pub response: PreRoutingResponse,
}

pub struct Pipeline<'deps> {
    pub gates: &'deps PlacementGates<'deps>,
    pub classifier: Classifier<'deps>,
    pub plugins: &'deps [Arc<dyn RoutingPlugin>],
    pub lexical: &'deps LexicalRules,
    pub semantic: Option<&'deps dyn turn::Semantic>,
    pub vision: Option<&'deps VisionSettings>,
    pub adaptive: Option<&'deps Mutex<AdaptivePlacement>>,
    pub cache_cost: Option<&'deps CacheCostRouting<'deps>>,
    pub session: &'deps session_config::Config,
    pub pins: &'deps dyn SessionPinCache,
}

pub trait Translations: RouteCallTypes<CallType> + Sync {
    fn mappings(&self) -> Vec<MappedHandler<'_, CallType>>;
}

#[derive(Default)]
pub struct Observations<'call> {
    pub caller: CallerContext,
    pub compaction: Option<&'call dyn turn::PendingCompaction>,
    pub translations: Option<&'call dyn Translations>,
    pub encrypted_task: Option<&'call Json>,
    pub deadline: Option<Instant>,
}
