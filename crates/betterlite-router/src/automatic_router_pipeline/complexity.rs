use std::time::Duration;

use betterlite_config::sections::routing_plugins::DEFAULT_CLASSIFIER_TIMEOUT_MS;
use betterlite_models::decisions::Json;
use rand::Rng;

use crate::affinity_claims::AffinityClaims;
use crate::cache_cost_routing::CacheCostRouting;
use crate::classifier_message_text::encrypted::encrypted_classifier_task;
use crate::classifier_message_text::error::ClassifierTextError;
use crate::complexity_pipeline::turn::Semantic;
use crate::complexity_pipeline::{
    Classifier, ComplexityDecision, DefaultPool, Observations, Pipeline, PipelineError,
    SessionTurn as _,
};
use crate::complexity_placement::TierPlacement;
use crate::complexity_placement_gates::eligibility::GroupEligibility;
use crate::complexity_placement_gates::vision::VisionLookup;
use crate::complexity_placement_gates::{PlacementGates, PlacementTierPicker};
use crate::complexity_scoring::decision::SavingsBaseline;
use crate::complexity_sessions::ports::{SessionPinCache, SessionRequest};
use crate::complexity_turn_overrides::keywords::LexicalRules;
use crate::context_placement::ContextPlacement;
use crate::routing_plugins::classify::PluginClassifier;
use crate::strategy_registration::complexity::ComplexityStrategy;
use crate::strategy_registration::complexity::classifier::Classifier as Built;
use crate::tier_definitions::checks::ClassifierKind;

// what ComplexityRouter reads from its router and the gateway on a request; auto_router_preview lends the same set
pub struct ComplexityPorts<'deps> {
    pub placement: &'deps TierPlacement<'deps>,
    pub vision: &'deps dyn VisionLookup,
    pub eligibility: &'deps dyn GroupEligibility,
    pub pins: &'deps dyn SessionPinCache,
    pub semantic: Option<&'deps dyn Semantic>,
    pub cache_cost: Option<&'deps CacheCostRouting<'deps>>,
    pub savings_baseline: Option<SavingsBaseline<'deps>>,
}

pub type ResolveItem<'call, E> = dyn Fn(&Json) -> Result<Vec<Json>, E> + Sync + 'call;

// one async_pre_routing_hook call: the request, what the gateway observed about it, and the placement draw
pub struct ComplexityCall<'call, E> {
    pub request: SessionRequest<'call>,
    pub observations: Observations<'call>,
    pub resolve_item: Option<&'call ResolveItem<'call, E>>,
    pub random: &'call mut (dyn Rng + Send),
}

// Cache costing and the placement gates must read the same tier configuration and output limits.
#[must_use]
pub const fn placement<'deps>(
    strategy: &'deps ComplexityStrategy,
    context: &'deps ContextPlacement<'deps>,
    claims: &'deps AffinityClaims,
) -> TierPlacement<'deps> {
    TierPlacement {
        config: &strategy.placement,
        tiers: &strategy.resolved.tiers,
        default_model: Some(strategy.default_model.as_str()),
        context,
        claims,
        model_name: strategy.model_name.as_str(),
        tier_affinity_config: strategy.tier_affinity_config.as_str(),
        deployment_pin: strategy.sessions.uses_deployment_pin(),
        session_affinity_ttl_seconds: strategy.sessions.session_affinity_ttl_seconds,
    }
}

// ComplexityRouter.async_pre_routing_hook: B366's pipeline over one registered strategy and the ports
pub async fn decide<E>(
    strategy: &ComplexityStrategy,
    ports: &ComplexityPorts<'_>,
    call: ComplexityCall<'_, E>,
) -> Result<Option<ComplexityDecision>, E>
where
    E: From<PipelineError> + From<ClassifierTextError>,
{
    let gates = PlacementGates {
        config: strategy.gates,
        scoring: &strategy.scoring,
        placement: ports.placement,
        deployments: ports.placement.context.deployments,
        vision: ports.vision,
        turn_settings: &strategy.turns,
        eligibility: ports.eligibility,
        picker: &PlacementTierPicker {
            placement: ports.placement,
        },
        plugins: strategy.sessions.plugins_configured.0,
        savings_baseline: ports.savings_baseline,
    };
    let encrypted = call.encrypted(&gates)?;
    route(strategy, ports, &gates, call, encrypted.as_ref())
        .await
        .map_err(E::from)
}

impl<E> ComplexityCall<'_, E>
where
    E: From<ClassifierTextError>,
{
    fn encrypted(&self, gates: &PlacementGates<'_>) -> Result<Option<Json>, E> {
        let Some(resolve) = self.resolve_item else {
            return Ok(None);
        };
        let request = &self.request;
        let input = request
            .input
            .or_else(|| request.request_kwargs.get("input"));
        let messages = request.messages.is_some_and(|rows| !rows.is_empty());
        let markers = gates.markers(request.request_kwargs);
        encrypted_classifier_task(input, messages, resolve, &markers)
    }
}

async fn route<E>(
    strategy: &ComplexityStrategy,
    ports: &ComplexityPorts<'_>,
    gates: &PlacementGates<'_>,
    call: ComplexityCall<'_, E>,
    encrypted: Option<&Json>,
) -> Result<Option<ComplexityDecision>, PipelineError> {
    let observations = Observations {
        encrypted_task: encrypted.or(call.observations.encrypted_task),
        ..call.observations
    };
    Pipeline {
        gates,
        classifier: classifier(strategy, custom_classifier(strategy).as_ref()),
        plugins: strategy
            .plugins
            .as_ref()
            .map_or(&[][..], |tier| tier.plugins.as_slice()),
        lexical: &LexicalRules::compile(
            &strategy.resolved.tiers,
            &strategy.turns.keyword_tier_rules,
        )?,
        semantic: ports.semantic,
        // only a classifier that calls a model reads image parts, under that model's own vision settings
        vision: match &strategy.classifier {
            Built::Llm(service) => Some(&service.settings.vision),
            Built::Capability(service) => Some(&service.settings.llm.vision),
            Built::Scorer(_) | Built::Predictor(_) => None,
        },
        adaptive: strategy.adaptive.as_ref(),
        cache_cost: ports.cache_cost,
        session: &strategy.sessions,
        pins: ports.pins,
    }
    .classify_and_route(call.request, &observations, call.random)
    .await
}

// aclassify's dispatch over the classifier ComplexityRouter.__init__ built
fn classifier<'deps>(
    strategy: &'deps ComplexityStrategy,
    custom: Option<&'deps PluginClassifier<'deps>>,
) -> Classifier<'deps> {
    match &strategy.classifier {
        Built::Scorer(scorer) => custom.map_or(Classifier::Heuristic(scorer), Classifier::Custom),
        Built::Predictor(predictor) => Classifier::HeuristicV2(predictor),
        Built::Llm(service) => {
            let llm = service.settings.llm.as_ref();
            let pool = DefaultPool {
                tiers: &strategy.resolved.tiers,
                model: Some(strategy.default_model.as_str()),
            };
            Classifier::Llm(
                service,
                llm.map_or("", |settings| settings.model.as_str()),
                pool,
            )
        }
        Built::Capability(service) => Classifier::Capability(service, &service.settings.llm.model),
    }
}

// classifier_type custom asks the router's classifier plugin, and its scorer stands by for the fallback
fn custom_classifier(strategy: &ComplexityStrategy) -> Option<PluginClassifier<'_>> {
    let Built::Scorer(scorer) = &strategy.classifier else {
        return None;
    };
    if strategy.turns.classifier_type != ClassifierKind::Custom {
        return None;
    }
    let plugins = strategy.plugins.as_ref();
    let timeout = Duration::from_millis(DEFAULT_CLASSIFIER_TIMEOUT_MS);
    Some(PluginClassifier {
        plugin: plugins.and_then(|tier| tier.classifier.as_deref()),
        tiers: &strategy.resolved.tiers,
        classifier_fallback: strategy.fallback,
        scorer,
        timeout: plugins.map_or(timeout, |tier| tier.classifier_timeout),
        default_model: Some(strategy.default_model.as_str()),
    })
}
