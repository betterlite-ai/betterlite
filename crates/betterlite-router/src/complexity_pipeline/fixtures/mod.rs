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
use rand::{Rng, SeedableRng as _, rngs::StdRng};
use serde::{Deserialize, Serialize};

use crate::affinity_claims::AffinityClaims;
use crate::affinity_claims::error::AffinityError;
use crate::affinity_claims::local::LocalPins;
use crate::bandit_math::sampler::QualitySampler;
use crate::catalog_updates::catalog::DeploymentCatalog;
use crate::complexity_adaptive_placement::AdaptivePlacement;
use crate::complexity_adaptive_placement::facts::ModelFacts;
use crate::complexity_adaptive_placement::settings::PlacementSettings;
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
use crate::routing_plugins::RoutingPlugin;
use crate::routing_plugins::classify::PluginClassifier;
use crate::routing_value_store::StoreSettings;
use crate::tier_definitions::checks::ClassifierFallback;
use crate::tier_definitions::model::{TierModelEntry, TierPool, TierSet};

use self::ports::KeepBase;
use super::{Classifier, ComplexityDecision, Observations, Pipeline, PipelineError};

mod ports;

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
    pub settings: Settings,
    pub session: complexity_sessions::Config,
    pub default_model: Option<String>,
    pub vision: Vec<String>,
    pub unhealthy: Option<String>,
    pub windows: BTreeMap<String, u64>,
    pub probes: Mutex<Vec<String>>,
    pub pin: Mutex<Option<Json>>,
    pub pending: bool,
}

fn entry(model: &str) -> TierModelEntry {
    TierModelEntry {
        model_name: model.to_owned(),
        params: JsonMap::new(),
    }
}

fn catalog(scene: &Scenario) -> (TierSet, DeploymentCatalog) {
    let mut deployments = DeploymentCatalog::default();
    let mut pools = BTreeMap::new();
    for (name, model) in [
        ("SIMPLE", "fast"),
        ("MEDIUM", "base"),
        ("COMPLEX", "sight"),
        ("REASONING", "deep"),
    ] {
        let pool = if scene.mode == Mode::Filtered && name == "MEDIUM" {
            TierPool::Pool(vec![entry("blocked"), entry(model)])
        } else {
            TierPool::Single(entry(model))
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

fn claims() -> Result<AffinityClaims, TierPlacementError> {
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
            config: &context_placement::Config {
                enabled: true,
                buffer: context_placement::DEFAULT_BUFFER,
            },
            deployments: &deployments,
            model_info: self,
            counter: self,
        };
        let placement = TierPlacement {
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
            compaction_pending: self.pending,
        };
        self.select(&placement, request, random).await
    }

    async fn select(
        &self,
        placement: &TierPlacement<'_>,
        request: SessionRequest<'_>,
        random: &mut (dyn Rng + Send),
    ) -> Result<Option<ComplexityDecision>, PipelineError> {
        let scoring = Config::resolve(&complexity_scoring::Config::default())?;
        let scorer = Scorer::new(scoring.clone())?;
        let gates = PlacementGates {
            config: complexity_placement_gates::Config {
                modality_routing: true,
                modality_pin_override: true,
            },
            scoring: &scoring,
            placement,
            deployments: placement.context.deployments,
            vision: self,
            turn_settings: &self.settings,
            eligibility: self,
            picker: &PlacementTierPicker { placement },
            plugins: self.mode == Mode::Filtered,
            savings_baseline: None,
        };
        let plugin = PluginClassifier {
            plugin: Some(self),
            tiers: placement.tiers,
            classifier_fallback: ClassifierFallback::DefaultModel,
            scorer: &scorer,
            timeout: Duration::from_secs(1),
            default_model: placement.default_model,
        };
        self.classify(&gates, &plugin, request, random).await
    }

    async fn classify(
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
        let adaptive = if self.mode == Mode::Adaptive {
            let defaults = PlacementSettings::default();
            let settings = PlacementSettings {
                adaptive: true,
                ..defaults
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
        let policy: Arc<dyn RoutingPlugin> = Arc::new(KeepBase);
        let pipeline = Pipeline {
            gates,
            classifier,
            plugins: &[policy],
            lexical: &LexicalRules::compile(tiers, &self.settings.keyword_tier_rules)?,
            semantic: None,
            vision: None,
            adaptive: adaptive.as_ref(),
            cache_cost: None,
            session: &self.session,
            pins: self,
        };
        pipeline
            .classify_and_route(request, &Observations::default(), random)
            .await
    }
}
