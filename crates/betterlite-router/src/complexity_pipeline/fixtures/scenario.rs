use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::sections::{
    complexity_placement, complexity_placement_gates, complexity_scoring, complexity_sessions,
    context_placement,
};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_prompts::message_content::Message;
use indexmap::IndexMap;
use rand::{Rng, SeedableRng as _, rngs::StdRng};
use serde::{Deserialize, Serialize};

use crate::affinity_claims::AffinityClaims;
use crate::affinity_claims::error::AffinityError;
use crate::affinity_claims::local::LocalPins;
use crate::bandit_math::sampler::QualitySampler;
use crate::cache_cost_routing::CacheCostRouting;
use crate::catalog_updates::catalog::DeploymentCatalog;
use crate::classifier_context::images::VisionSettings;
use crate::compaction_state::SharedCompactionState;
use crate::complexity_adaptive_placement::AdaptivePlacement;
use crate::complexity_adaptive_placement::facts::ModelFacts;
use crate::complexity_adaptive_placement::settings::PlacementSettings;
use crate::complexity_pipeline::turn::{PendingCompaction, Semantic};
use crate::complexity_placement::TierPlacement;
use crate::complexity_placement::error::TierPlacementError;
use crate::complexity_placement_gates::{PlacementGates, PlacementTierPicker};
use crate::complexity_scoring::classify::Scorer;
use crate::complexity_scoring::config::Config;
use crate::complexity_sessions::ports::SessionRequest;
use crate::complexity_turn_overrides::keywords::LexicalRules;
use crate::complexity_turn_overrides::settings::Settings;
use crate::context_placement::ContextPlacement;
use crate::context_placement::request::OutOfBand;
use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_predicates::JsonMap;
use crate::routing_plugins::classify::PluginClassifier;
use crate::routing_plugins::{RoutingContext, RoutingPlugin};
use crate::routing_value_store::StoreSettings;
use crate::semantic_router::service::CallerContext;
use crate::tier_definitions::checks::ClassifierFallback;
use crate::tier_definitions::model::{TierModelEntry, TierPool, TierSet};

use super::ports::KeepBase;
use crate::complexity_pipeline::{
    Classifier, ComplexityDecision, Observations, Pipeline, PipelineError, Translations,
};

const CONTEXT: context_placement::Config = context_placement::Config {
    enabled: true,
    buffer: context_placement::DEFAULT_BUFFER,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Heuristic,
    Filtered,
    Cancelled,
    Defaulted,
    Adaptive,
}

#[derive(Default)]
pub struct Scenario {
    pub mode: Mode,
    pub warm: Option<CacheCostRouting<'static>>,
    pub translations: Option<&'static dyn Translations>,
    pub policy: Arc<Mutex<Option<RoutingContext>>>,
    pub classification: Mutex<Option<RoutingContext>>,
    pub classifier_vision: Option<VisionSettings>,
    pub semantic: Option<Arc<dyn Semantic>>,
    pub settings: Settings,
    pub session: complexity_sessions::Config,
    pub default_model: Option<String>,
    pub vision: Vec<String>,
    pub unhealthy: Option<String>,
    pub windows: BTreeMap<String, u64>,
    pub probes: Mutex<Vec<String>>,
    pub pin: Mutex<Option<Json>>,
    pub compaction: Option<SharedCompactionState<()>>,
}

fn catalog(scene: &Scenario) -> (TierSet, DeploymentCatalog) {
    let mut deployments = DeploymentCatalog::default();
    let mut pools = IndexMap::new();
    for (name, model) in [
        ("SIMPLE", "fast"),
        ("MEDIUM", "base"),
        ("COMPLEX", "sight"),
        ("REASONING", "deep"),
    ] {
        let entry = TierModelEntry {
            model_name: model.to_owned(),
            params: IndexMap::new(),
        };
        let pool = if scene.mode == Mode::Filtered && name == "MEDIUM" {
            TierPool::Pool(vec![
                TierModelEntry {
                    model_name: "blocked".to_owned(),
                    params: IndexMap::new(),
                },
                entry,
            ])
        } else {
            TierPool::Single(entry)
        };
        pools.insert(name.to_owned(), pool);
        deployments.push(DeploymentSpec {
            model_name: model.to_owned(),
            litellm_params: JsonMap::from([("model".to_owned(), Json::Text(model.to_owned()))]),
            model_info: JsonMap::new(),
            extra: JsonMap::new(),
        });
    }
    let tiers = TierSet {
        pools,
        definitions: None,
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
    };
    (tiers, deployments)
}

pub fn claims() -> Result<AffinityClaims, TierPlacementError> {
    let options = StoreSettings {
        max_size_in_memory: None,
        default_ttl_seconds: None,
        max_size_per_item: None,
        loaded_max_size_per_item_kib: 128,
    };
    let local = LocalPins::new(options, Arc::new(|| 0.0_f64)).map_err(AffinityError::Cache)?;
    Ok(AffinityClaims {
        local,
        shared: None,
    })
}

impl Scenario {
    #[cfg(test)]
    pub async fn decide(
        &self,
        body: &[Message],
    ) -> Result<Option<ComplexityDecision>, PipelineError> {
        let mut random = StdRng::seed_from_u64(42);
        self.run(body, None, &mut JsonMap::new(), &mut random).await
    }

    pub async fn run(
        &self,
        body: &[Message],
        resolved: Option<&[ChatMessage]>,
        kwargs: &mut JsonMap,
        random: &mut (dyn Rng + Send),
    ) -> Result<Option<ComplexityDecision>, PipelineError> {
        let (tiers, deployments) = catalog(self);
        let context = ContextPlacement {
            config: &CONTEXT,
            deployments: &deployments,
            model_info: self,
            counter: self,
        };
        let placement = &TierPlacement {
            config: &complexity_placement::Config {
                return_raw_model_name: false,
                max_tokens_from_tier_model: false,
            },
            tiers: &tiers,
            default_model: self.default_model.as_deref(),
            context: &context,
            claims: &claims()?,
            model_name: "probe",
            tier_affinity_config: "test",
            deployment_pin: false,
            session_affinity_ttl_seconds: 3600,
        };
        let request = SessionRequest {
            model: "probe",
            request_kwargs: kwargs,
            messages: Some(body),
            resolved,
            input: None,
            specific_deployment: false,
            out_of_band: OutOfBand::default(),
            compaction_pending: false,
        };
        let scoring = Config::resolve(&complexity_scoring::Config::default())?;
        let scorer = Scorer::new(scoring.clone())?;
        let picker = PlacementTierPicker { placement };
        let (gates, plugin) = self.services(&picker, &scoring, &scorer);
        self.route_request(&gates, &plugin, request, random).await
    }

    fn services<'deps>(
        &'deps self,
        picker: &'deps PlacementTierPicker<'deps>,
        scoring: &'deps Config,
        scorer: &'deps Scorer,
    ) -> (PlacementGates<'deps>, PluginClassifier<'deps>) {
        let placement = picker.placement;
        let gates = PlacementGates {
            config: complexity_placement_gates::Config {
                modality_routing: true,
                modality_pin_override: true,
            },
            scoring,
            placement,
            deployments: placement.context.deployments,
            vision: self,
            turn_settings: &self.settings,
            eligibility: self,
            picker,
            plugins: self.mode == Mode::Filtered,
            savings_baseline: None,
        };
        let plugin = PluginClassifier {
            plugin: Some(self),
            tiers: placement.tiers,
            classifier_fallback: ClassifierFallback::DefaultModel,
            scorer,
            timeout: Duration::from_secs(1),
            default_model: placement.default_model,
        };
        (gates, plugin)
    }

    async fn route_request(
        &self,
        gates: &PlacementGates<'_>,
        plugin: &PluginClassifier<'_>,
        request: SessionRequest<'_>,
        random: &mut (dyn Rng + Send),
    ) -> Result<Option<ComplexityDecision>, PipelineError> {
        let tiers = gates.placement.tiers;
        let classifier = match self.mode {
            Mode::Heuristic | Mode::Adaptive => Classifier::Heuristic(plugin.scorer),
            Mode::Cancelled | Mode::Filtered | Mode::Defaulted => Classifier::Custom(plugin),
        };
        let adaptive = self.adaptive(tiers)?;
        let policy: Arc<dyn RoutingPlugin> = Arc::new(KeepBase(Arc::clone(&self.policy)));
        let pipeline = Pipeline {
            gates,
            classifier,
            plugins: &[policy],
            lexical: &LexicalRules::compile(tiers, &self.settings.keyword_tier_rules)?,
            semantic: self.semantic.as_deref(),
            vision: self.classifier_vision.as_ref(),
            adaptive: adaptive.as_ref(),
            cache_cost: self.warm.as_ref(),
            session: &self.session,
            pins: self,
        };
        let observations = Observations {
            translations: self.translations,
            compaction: self
                .compaction
                .as_ref()
                .map(|state| -> &dyn PendingCompaction { state }),
            encrypted_task: None,
            deadline: None,
            caller: CallerContext::default(),
        };
        pipeline
            .classify_and_route(request, &observations, random)
            .await
    }

    fn adaptive(&self, tiers: &TierSet) -> Result<Option<Mutex<AdaptivePlacement>>, PipelineError> {
        let adaptive = if self.mode == Mode::Adaptive {
            let defaults = PlacementSettings::default();
            let settings = PlacementSettings {
                adaptive: true,
                eligible: defaults.eligible,
                weights: defaults.weights,
                tier_distance_penalty: defaults.tier_distance_penalty,
            };
            let sampler = QualitySampler::Beta(Box::new(StdRng::seed_from_u64(7)));
            Some(Mutex::new(AdaptivePlacement::new(
                settings,
                tiers,
                &ModelFacts::default(),
                sampler,
            )?))
        } else {
            None
        };
        Ok(adaptive)
    }
}
