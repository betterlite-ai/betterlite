use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_prompts::message_content::Message;

use crate::cache_cost_routing::PreRoutingResponse;
use crate::complexity_placement::RetainedPin;
use crate::context_placement::fit::ContextFit;
use crate::context_placement::request::OutOfBand;
use crate::router_predicates::JsonMap;

use super::error::SessionCacheError;

// the session pin's router cache: a backend failure is swallowed like DualCache's Exception catch, cancellation propagates
#[async_trait]
pub trait SessionPinCache: Send + Sync {
    async fn get(&self, key: &str) -> Result<Option<Json>, SessionCacheError>;
    async fn set(&self, key: &str, value: Json, ttl_seconds: u32) -> Result<(), SessionCacheError>;
}

pub struct ClassifyRequest<'request> {
    pub model: &'request str,
    pub request_kwargs: &'request mut JsonMap,
    pub messages: Option<&'request [Message]>,
    pub input: Option<&'request Json>,
    pub specific_deployment: bool,
    pub conversation_continuing: bool,
    pub resolved_messages: Option<&'request [ChatMessage]>,
    pub context_fit: &'request ContextFit,
}

// _classify_and_route as B366 will compose it; B335 only decides whether the result is pinnable
#[async_trait]
pub trait ClassifyRoute: Send + Sync {
    async fn classify_route(&self, request: ClassifyRequest<'_>) -> Option<PreRoutingResponse>;
}

pub struct CacheAdjustRequest<'request> {
    pub response: Option<PreRoutingResponse>,
    pub messages: Option<&'request [Message]>,
    pub request_kwargs: &'request JsonMap,
    pub context_fit: &'request ContextFit,
}

// _apply_prompt_cache_routing as B337 exposes it
#[async_trait]
pub trait CacheAdjust: Send + Sync {
    async fn adjust(&self, request: CacheAdjustRequest<'_>) -> Option<PreRoutingResponse>;
}

pub struct GateRequest<'request> {
    pub messages: Option<&'request [Message]>,
    pub input: Option<&'request Json>,
    pub resolved_messages: Option<&'request [ChatMessage]>,
    pub request_kwargs: &'request JsonMap,
    pub context_fit: &'request ContextFit,
    pub retained_pin: Option<&'request RetainedPin>,
}

// _gate_response_modality and _gate_response_health as B352 exposes them
#[async_trait]
pub trait ResponseGates: Send + Sync {
    async fn gate(
        &self,
        response: PreRoutingResponse,
        request: GateRequest<'_>,
    ) -> PreRoutingResponse;
}

// async_pre_routing_hook's inputs besides the resolved collaborators
pub struct SessionRequest<'request> {
    pub model: &'request str,
    pub request_kwargs: &'request mut JsonMap,
    pub messages: Option<&'request [Message]>,
    pub resolved: Option<&'request [ChatMessage]>,
    pub input: Option<&'request Json>,
    pub specific_deployment: bool,
    // B386's prompt carriers, which the resolved message list never holds
    pub out_of_band: OutOfBand<'request>,
    pub compaction_pending: bool,
}
