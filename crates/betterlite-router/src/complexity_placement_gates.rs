use async_trait::async_trait;
use betterlite_config::sections::complexity_placement_gates as section;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_prompts::message_content::Message;
use rand::Rng;
use tokio::time::Instant;

use crate::cache_cost_routing::PreRoutingResponse;
use crate::catalog_updates::catalog::DeploymentCatalog;
use crate::complexity_placement::{RetainedPin, TierChoice, TierPlacement};
use crate::complexity_scoring::config::Config as ScoringConfig;
use crate::complexity_scoring::decision::SavingsBaseline;
use crate::complexity_scoring::tier::Tier;
use crate::complexity_turn_overrides::settings::Settings as TurnSettings;
use crate::context_placement::fit::ContextFit;
use crate::router_predicates::JsonMap;

use self::eligibility::GroupEligibility;
use self::error::{GateError, PickError};
use self::vision::VisionLookup;

pub mod eligibility;
pub mod error;
mod health;
mod modality;
mod previous;
mod tests;
pub mod vision;

// everything a gate reads off the request besides the routed response
pub struct GateRequest<'request> {
    pub messages: Option<&'request [Message]>,
    pub input: Option<&'request Json>,
    pub resolved_messages: Option<&'request [ChatMessage]>,
    pub request_kwargs: &'request mut JsonMap,
    pub context_fit: &'request ContextFit,
    pub retained_pin: Option<&'request RetainedPin>,
    pub deadline: Option<Instant>,
}

// one _pick_model_for_tier call: the tier, the allowed pool, and the body a pick may restamp
pub struct PickRequest<'request> {
    pub tier: &'request Tier,
    pub messages: Option<&'request [Message]>,
    pub resolved_messages: Option<&'request [ChatMessage]>,
    pub request_kwargs: &'request mut JsonMap,
    pub random: &'request mut (dyn Rng + Send),
    pub allowed_models: &'request [String],
    pub retained_pin: Option<&'request RetainedPin>,
}

// _pick_model_for_tier as the gates call it: B334's placement, or a router whose plugins filter the pool
#[async_trait]
pub trait TierPicker: Send + Sync {
    async fn pick(&self, request: PickRequest<'_>) -> Result<String, PickError>;
}

pub struct PlacementTierPicker<'deps> {
    pub placement: &'deps TierPlacement<'deps>,
}

#[async_trait]
impl TierPicker for PlacementTierPicker<'_> {
    async fn pick(&self, request: PickRequest<'_>) -> Result<String, PickError> {
        let choice = TierChoice {
            tier: request.tier,
            allowed_models: Some(request.allowed_models),
            retained_pin: request.retained_pin,
        };
        let placed = self
            .placement
            .place_tier(&choice, request.request_kwargs, request.random)
            .await?;
        Ok(placed.model)
    }
}

// _gate_response_modality and _gate_response_health over one deployment's resolved config
pub struct PlacementGates<'deps> {
    pub config: section::Config,
    pub scoring: &'deps ScoringConfig,
    pub placement: &'deps TierPlacement<'deps>,
    pub deployments: &'deps DeploymentCatalog,
    pub vision: &'deps dyn VisionLookup,
    pub turn_settings: &'deps TurnSettings,
    pub eligibility: &'deps dyn GroupEligibility,
    pub picker: &'deps dyn TierPicker,
    pub plugins: bool,
    pub savings_baseline: Option<SavingsBaseline<'deps>>,
}

// the two gates B366 calls, each a module of its own so one gate's rules never sit beside the other's
impl PlacementGates<'_> {
    // _gate_response_modality: an image request never stays on a model that rules images out
    pub async fn gate_modality(
        &self,
        response: PreRoutingResponse,
        request: GateRequest<'_>,
        random: &mut (dyn Rng + Send),
    ) -> Result<PreRoutingResponse, GateError> {
        modality::gate_modality(self, response, request, random).await
    }

    // _gate_response_health: a group the dispatch would reject is replaced from its compatible neighbourhood
    pub async fn gate_health(
        &self,
        response: PreRoutingResponse,
        request: GateRequest<'_>,
        random: &mut (dyn Rng + Send),
    ) -> Result<PreRoutingResponse, GateError> {
        health::gate_health(self, response, request, random).await
    }
}
