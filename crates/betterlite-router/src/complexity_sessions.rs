use betterlite_config::sections::complexity_sessions as section;
use betterlite_models::decisions::Json;
use rand::Rng;

use crate::affinity_claims::identity::session_id_from_request_kwargs;
use crate::cache_cost_routing::PreRoutingResponse;
use crate::classifier_message_text::asks::{conversation_is_continuing, newest_turn_is_human_ask};
use crate::classifier_message_text::markers::{
    MarkerPair, is_codex_user_agent, reminder_markers_for_request,
};
use crate::complexity_placement::params_on_request::mark_raw_model_name;
use crate::complexity_placement::{RetainedPin, TierChoice, TierPlacement};
use crate::complexity_scoring::tier::Tier;
use crate::complexity_turn_overrides::plan::matched_plan_mode_signal;
use crate::complexity_turn_overrides::settings::Settings as TurnSettings;
use crate::context_placement::request::RequestFacts;
use crate::router_predicates::JsonMap;

pub mod error;
mod pins;
pub mod ports;
mod replay;
mod tests;

use self::error::{SessionCacheError, SessionError};
use self::pins::{
    decision_is_pinnable, decision_tier, parse_session_affinity_pin, session_affinity_cache_key,
    session_affinity_cache_value,
};
use self::ports::{
    CacheAdjust, CacheAdjustRequest, ClassifyRequest, ClassifyRoute, GateRequest, ResponseGates,
    SessionPinCache, SessionRequest,
};
use self::replay::ReplayRequest;

pub struct SessionRouting<'deps> {
    pub placement: &'deps TierPlacement<'deps>,
    pub session: &'deps section::Config,
    pub turn_settings: &'deps TurnSettings,
    pub cache: &'deps dyn SessionPinCache,
    pub classifier: &'deps dyn ClassifyRoute,
    pub cache_adjust: &'deps dyn CacheAdjust,
    pub gates: &'deps dyn ResponseGates,
    pub adaptive: bool,
}

impl SessionRouting<'_> {
    // ComplexityRouter.async_pre_routing_hook: replay a held pin, or classify and pin the result
    pub async fn pre_route<R>(
        &self,
        request: SessionRequest<'_>,
        random: &mut R,
    ) -> Result<Option<PreRoutingResponse>, SessionError>
    where
        R: Rng + ?Sized,
    {
        let SessionRequest {
            model,
            request_kwargs,
            messages,
            resolved,
            input,
            specific_deployment,
            out_of_band,
            compaction_pending,
        } = request;
        mark_raw_model_name(self.placement.config, request_kwargs);
        let facts = RequestFacts {
            messages: resolved,
            out_of_band,
            compaction_pending,
        };
        let context_fit = self
            .placement
            .context
            .request_context_fit(self.placement.tiers, self.placement.default_model, &facts)
            .await;
        let markers = request_markers(self.turn_settings, request_kwargs);
        let conversation_continuing = conversation_is_continuing(resolved);
        let session_id = if self.session.uses_tier_pin() {
            session_id_from_request_kwargs(request_kwargs)?
        } else {
            None
        };
        let cache_key = match &session_id {
            Some(id) => Some(session_affinity_cache_key(
                self.placement.model_name,
                id,
                request_kwargs,
            )?),
            None => None,
        };
        // session_affinity replays pins on asks too; user_turn replays only continuations
        let pin_replay_allowed =
            self.session.session_affinity || !newest_turn_is_human_ask(resolved, &markers)?;
        if let Some(key) = cache_key.as_deref()
            && pin_replay_allowed
        {
            let pinned_value = self.read_pin(key).await?;
            if let Some(pinned) = pinned_value.as_ref().and_then(|value| {
                parse_session_affinity_pin(value, &self.placement.tiers.tier_names())
            }) {
                let replay = ReplayRequest {
                    request_kwargs: &mut *request_kwargs,
                    messages,
                    input,
                    resolved,
                    facts,
                    context_fit: &context_fit,
                    conversation_continuing,
                    cache_key: key,
                    pinned,
                    marker_pairs: &markers,
                };
                if let Some(response) = self.replay(replay, random).await? {
                    return Ok(Some(self.with_deployment_affinity(response)));
                }
            }
        }
        let routed = self
            .classifier
            .classify_route(ClassifyRequest {
                model,
                request_kwargs: &mut *request_kwargs,
                messages,
                input,
                specific_deployment,
                conversation_continuing,
                resolved_messages: resolved,
                context_fit: &context_fit,
            })
            .await;
        let adjusted = self
            .cache_adjust
            .adjust(CacheAdjustRequest {
                response: routed,
                messages,
                request_kwargs: &*request_kwargs,
                context_fit: &context_fit,
            })
            .await;
        let gated = match adjusted {
            Some(response) => Some(
                self.gates
                    .gate(
                        response,
                        GateRequest {
                            messages,
                            input,
                            resolved_messages: resolved,
                            request_kwargs: &*request_kwargs,
                            context_fit: &context_fit,
                            retained_pin: None,
                        },
                    )
                    .await,
            ),
            None => None,
        };
        // Sentinel presence, not the plan_mode cause, gates the pin write; the test runs after the earlier gates, as Python's short-circuit does
        let pinnable = cache_key.is_some()
            && gated.is_some()
            && decision_is_pinnable(
                gated
                    .as_ref()
                    .and_then(|response| response.routing_decision.as_ref()),
            )
            && matched_plan_mode_signal(self.turn_settings, Some(&*request_kwargs), resolved)?
                .is_none();
        if pinnable && let (Some(key), Some(response)) = (cache_key.as_deref(), gated.as_ref()) {
            let tier = decision_tier(response.routing_decision.as_ref());
            self.write_pin(key, &response.model, tier).await?;
        }
        Ok(gated.map(|response| self.with_deployment_affinity(response)))
    }

    // _pick_model_for_tier without plugins, which the pin machinery excludes anyway
    pub(super) async fn place_model<R>(
        &self,
        tier: &Tier,
        allowed_models: Option<&[String]>,
        retained_pin: Option<&RetainedPin>,
        request_kwargs: &mut JsonMap,
        random: &mut R,
    ) -> Result<String, SessionError>
    where
        R: Rng + ?Sized,
    {
        let choice = TierChoice {
            tier,
            allowed_models,
            retained_pin,
        };
        let placed = self
            .placement
            .place_tier(&choice, request_kwargs, random)
            .await?;
        Ok(placed.model)
    }

    async fn read_pin(&self, cache_key: &str) -> Result<Option<Json>, SessionError> {
        match self.cache.get(cache_key).await {
            Ok(value) => Ok(value),
            Err(SessionCacheError::Backend { .. }) => Ok(None),
            Err(cancelled) => Err(SessionError::Cache(cancelled)),
        }
    }

    async fn write_pin(
        &self,
        cache_key: &str,
        model: &str,
        tier: Option<&str>,
    ) -> Result<(), SessionError> {
        let value = session_affinity_cache_value(model, tier);
        match self
            .cache
            .set(cache_key, value, self.session.session_affinity_ttl_seconds)
            .await
        {
            Ok(()) => Ok(()),
            Err(SessionCacheError::Backend { .. }) => Ok(()),
            Err(cancelled) => Err(SessionError::Cache(cancelled)),
        }
    }

    // _with_session_deployment_affinity: the deployment pin asks the request to hold its deployment
    const fn with_deployment_affinity(
        &self,
        mut response: PreRoutingResponse,
    ) -> PreRoutingResponse {
        if self.session.uses_deployment_pin() {
            response.session_affinity_ttl_seconds = Some(self.session.session_affinity_ttl_seconds);
        }
        response
    }
}

// _reminder_markers_for_request: the configured markers, else the client's own set
fn request_markers<'settings>(
    settings: &'settings TurnSettings,
    request_kwargs: &JsonMap,
) -> Vec<MarkerPair<'settings>> {
    match settings.reminder_markers.as_deref() {
        Some(pairs) => pairs
            .iter()
            .map(|pair| MarkerPair {
                open: pair.open.as_str(),
                close: pair.close.as_str(),
            })
            .collect(),
        None => {
            let active: &[MarkerPair<'static>] =
                reminder_markers_for_request(None, codex_user_agent(request_kwargs));
            active.to_vec()
        }
    }
}

// _reminder_markers_for_request reads the client prefix from litellm_metadata before metadata
fn codex_user_agent(request_kwargs: &JsonMap) -> bool {
    for key in ["litellm_metadata", "metadata"] {
        let Some(Json::Object(metadata)) = request_kwargs.get(key) else {
            continue;
        };
        let Some(Json::Text(user_agent)) = metadata.get("user_agent") else {
            continue;
        };
        if is_codex_user_agent(user_agent) {
            return true;
        }
    }
    false
}
