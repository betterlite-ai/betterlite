use betterlite_config::sections::complexity_sessions as section;
use betterlite_models::decisions::Json;
use rand::Rng;

use crate::affinity_claims::identity::session_id_from_request_kwargs;
use crate::cache_cost_routing::PreRoutingResponse;
use crate::classifier_message_text::asks::{conversation_is_continuing, newest_turn_is_human_ask};
use crate::classifier_message_text::markers::{
    MarkerPair, is_codex_user_agent, reminder_markers_for_request,
};
use crate::complexity_placement::TierPlacement;
use crate::complexity_placement::params_on_request::mark_raw_model_name;
use crate::complexity_turn_overrides::plan::matched_plan_mode_signal;
use crate::complexity_turn_overrides::settings::Settings as TurnSettings;
use crate::context_placement::fit::ContextFit;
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

// one pre-route run's request, its facts and the inputs the collaborators share
struct Prepared<'request, 'settings> {
    request: SessionRequest<'request>,
    facts: RequestFacts<'request>,
    context_fit: ContextFit,
    markers: Vec<MarkerPair<'settings>>,
    conversation_continuing: bool,
    cache_key: Option<String>,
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
        let mut prepared = self.prepare(request).await?;
        if let Some(response) = self.replay_pin(&mut prepared, random).await? {
            return Ok(Some(self.with_deployment_affinity(response)));
        }
        self.classify(&mut prepared).await
    }

    async fn prepare<'request, 'settings>(
        &'settings self,
        request: SessionRequest<'request>,
    ) -> Result<Prepared<'request, 'settings>, SessionError> {
        mark_raw_model_name(self.placement.config, request.request_kwargs);
        let facts = RequestFacts {
            messages: request.resolved,
            out_of_band: request.out_of_band,
            compaction_pending: request.compaction_pending,
        };
        let context_fit = self
            .placement
            .context
            .request_context_fit(self.placement.tiers, self.placement.default_model, &facts)
            .await;
        let markers = request_markers(self.turn_settings, request.request_kwargs);
        let conversation_continuing = conversation_is_continuing(request.resolved);
        let cache_key = self.cache_key(request.request_kwargs)?;
        Ok(Prepared {
            request,
            facts,
            context_fit,
            markers,
            conversation_continuing,
            cache_key,
        })
    }

    // session_affinity replays pins on asks too; user_turn replays only continuations
    async fn replay_pin<R>(
        &self,
        prepared: &mut Prepared<'_, '_>,
        random: &mut R,
    ) -> Result<Option<PreRoutingResponse>, SessionError>
    where
        R: Rng + ?Sized,
    {
        let replay_allowed = self.session.session_affinity
            || !newest_turn_is_human_ask(prepared.request.resolved, &prepared.markers)?;
        let Some(key) = prepared.cache_key.as_deref() else {
            return Ok(None);
        };
        if !replay_allowed {
            return Ok(None);
        }
        let stored = self.read_pin(key).await?;
        let Some(pinned) = stored.as_ref().and_then(|value| {
            parse_session_affinity_pin(value, &self.placement.tiers.tier_names())
        }) else {
            return Ok(None);
        };
        let request = ReplayRequest {
            request_kwargs: &mut *prepared.request.request_kwargs,
            messages: prepared.request.messages,
            input: prepared.request.input,
            resolved: prepared.request.resolved,
            facts: prepared.facts,
            context_fit: &prepared.context_fit,
            conversation_continuing: prepared.conversation_continuing,
            cache_key: key,
            pinned,
            marker_pairs: &prepared.markers,
        };
        replay::replay(self, request, random).await
    }

    async fn classify(
        &self,
        prepared: &mut Prepared<'_, '_>,
    ) -> Result<Option<PreRoutingResponse>, SessionError> {
        let request = &mut prepared.request;
        let routed = self
            .classifier
            .classify_route(ClassifyRequest {
                model: request.model,
                request_kwargs: &mut *request.request_kwargs,
                messages: request.messages,
                input: request.input,
                specific_deployment: request.specific_deployment,
                conversation_continuing: prepared.conversation_continuing,
                resolved_messages: request.resolved,
                context_fit: &prepared.context_fit,
            })
            .await;
        let adjusted = self
            .cache_adjust
            .adjust(CacheAdjustRequest {
                response: routed,
                messages: request.messages,
                request_kwargs: &*request.request_kwargs,
                context_fit: &prepared.context_fit,
            })
            .await;
        let gated = self.gate(prepared, adjusted).await;
        self.write_pin_if_pinnable(prepared, gated.as_ref()).await?;
        Ok(gated.map(|response| self.with_deployment_affinity(response)))
    }

    async fn gate(
        &self,
        prepared: &Prepared<'_, '_>,
        adjusted: Option<PreRoutingResponse>,
    ) -> Option<PreRoutingResponse> {
        let response = adjusted?;
        Some(
            self.gates
                .gate(
                    response,
                    GateRequest {
                        messages: prepared.request.messages,
                        input: prepared.request.input,
                        resolved_messages: prepared.request.resolved,
                        request_kwargs: &*prepared.request.request_kwargs,
                        context_fit: &prepared.context_fit,
                        retained_pin: None,
                    },
                )
                .await,
        )
    }

    // Sentinel presence, not the plan_mode cause, gates the pin write; the test runs after the earlier gates, as Python's short-circuit does
    async fn write_pin_if_pinnable(
        &self,
        prepared: &Prepared<'_, '_>,
        gated: Option<&PreRoutingResponse>,
    ) -> Result<(), SessionError> {
        let (Some(key), Some(response)) = (prepared.cache_key.as_deref(), gated) else {
            return Ok(());
        };
        if !decision_is_pinnable(response.routing_decision.as_ref()) {
            return Ok(());
        }
        let sentinel = matched_plan_mode_signal(
            self.turn_settings,
            Some(&*prepared.request.request_kwargs),
            prepared.request.resolved,
        )?;
        if sentinel.is_some() {
            return Ok(());
        }
        let tier = decision_tier(response.routing_decision.as_ref());
        self.write_pin(key, &response.model, tier).await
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
            Ok(()) | Err(SessionCacheError::Backend { .. }) => Ok(()),
            Err(cancelled) => Err(SessionError::Cache(cancelled)),
        }
    }

    fn cache_key(&self, request_kwargs: &JsonMap) -> Result<Option<String>, SessionError> {
        if !self.session.uses_tier_pin() {
            return Ok(None);
        }
        let Some(session_id) = session_id_from_request_kwargs(request_kwargs)? else {
            return Ok(None);
        };
        Ok(Some(session_affinity_cache_key(
            self.placement.model_name,
            &session_id,
            request_kwargs,
        )?))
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
    let Some(pairs) = settings.reminder_markers.as_deref() else {
        let active: &[MarkerPair<'static>] =
            reminder_markers_for_request(None, codex_user_agent(request_kwargs));
        return active.to_vec();
    };
    pairs
        .iter()
        .map(|pair| MarkerPair {
            open: pair.open.as_str(),
            close: pair.close.as_str(),
        })
        .collect()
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
