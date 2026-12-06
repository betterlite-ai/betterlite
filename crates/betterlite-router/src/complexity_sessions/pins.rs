use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use rand::Rng;

use crate::affinity_claims::error::AffinityError;
use crate::classifier_message_text::asks::{ExtractedAsk, newest_turn_ask};
use crate::classifier_message_text::error::ClassifierTextError;
use crate::classifier_message_text::markers::MarkerPair;
use crate::complexity_placement::pin::pin_model_for_tier;
use crate::complexity_placement::pools;
use crate::complexity_placement::{RetainedPin, Selection, TierPlacement};
use crate::complexity_scoring::decision::RoutingDecision;
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::complexity_turn_overrides::error::TurnOverrideError;
use crate::complexity_turn_overrides::settings::tier_severity;
use crate::router_predicates::JsonMap;
use crate::tier_definitions::model::{TierSet, label_for};

use super::error::SessionError;

pub const SESSION_AFFINITY_CACHE_PREFIX: &str = "complexity_router_session_affinity:v1";
pub const CLASSIFIER_CIRCUIT_OPEN_SIGNAL: &str = "classifier-circuit-open";

const UNSCOPED_CALLER: &str = "unscoped";
const USER_API_KEY_HASH: &str = "user_api_key_hash";
const MODEL: &str = "model";
const TIER: &str = "tier";
const CAUSE: &str = "cause";
const CONTEXT_ESCALATED: &str = "context_escalated";
const SIGNALS: &str = "signals";
const LITELLM_METADATA: &str = "litellm_metadata";
const METADATA: &str = "metadata";

// _decision_is_pinnable: a transient cause or observation must not hold the session
const NOT_PINNABLE_CAUSES: [&str; 7] = [
    "default_model_fallback",
    "plan_mode",
    "housekeeping",
    "modality_escalation",
    "modality_pin_override",
    "health_failover",
    "health_default_fallback",
];

// _SessionAffinityPin: the model a session holds and the tier it was decided for
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPin {
    pub model: String,
    pub tier: Option<Tier>,
}

impl SessionPin {
    // the pin _pin_model_for_tier receives on a replay
    pub fn retained(&self) -> RetainedPin {
        RetainedPin {
            model: self.model.clone(),
            tier: self.tier.as_ref().map(|tier| tier.name().to_owned()),
        }
    }
}

// _parse_session_affinity_pin: a bare model string, or a model/tier pair; an unknown tier rejects the pin
#[must_use]
pub fn parse_session_affinity_pin(value: &Json, active_tiers: &[&str]) -> Option<SessionPin> {
    match value {
        Json::Text(model) => Some(SessionPin {
            model: model.clone(),
            tier: None,
        }),
        Json::Object(fields) => parse_pin_parts(fields.get(MODEL), fields.get(TIER), active_tiers),
        Json::List(items) if items.len() == 2 => {
            parse_pin_parts(items.first(), items.get(1), active_tiers)
        }
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) => None,
    }
}

fn parse_pin_parts(
    model: Option<&Json>,
    tier_value: Option<&Json>,
    active_tiers: &[&str],
) -> Option<SessionPin> {
    let Some(Json::Text(text)) = model else {
        return None;
    };
    let tier = match tier_value {
        None | Some(Json::Null) => None,
        Some(Json::Text(name)) if active_tiers.iter().any(|active| active == name) => {
            ComplexityTier::built_in(name).map_or_else(
                || Some(Tier::Named(name.clone())),
                |built| Some(Tier::BuiltIn(built)),
            )
        }
        Some(Json::Text(_) | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return None;
        }
    };
    Some(SessionPin {
        model: text.clone(),
        tier,
    })
}

// _session_affinity_cache_value: the cache stores the model and the tier name, null when it holds none
#[must_use]
pub fn session_affinity_cache_value(model: &str, tier: Option<&str>) -> Json {
    let mut fields = JsonMap::with_capacity(2);
    fields.insert(MODEL.to_owned(), Json::Text(model.to_owned()));
    fields.insert(
        TIER.to_owned(),
        tier.map_or(Json::Null, |name| Json::Text(name.to_owned())),
    );
    Json::Object(fields)
}

// _iter_metadata_dicts: metadata lands on litellm_metadata or metadata, in that precedence
fn metadata_dicts(request_kwargs: &JsonMap) -> Vec<&JsonMap> {
    let mut dicts = Vec::with_capacity(2);
    for key in [LITELLM_METADATA, METADATA] {
        if let Some(Json::Object(metadata)) = request_kwargs.get(key) {
            dicts.push(metadata);
        }
    }
    dicts
}

// _get_user_api_key_hash_from_request_kwargs: the proxy-derived hash, never the client's user param
fn user_api_key_hash(request_kwargs: &JsonMap) -> Result<Option<String>, AffinityError> {
    for metadata in metadata_dicts(request_kwargs) {
        match metadata.get(USER_API_KEY_HASH) {
            None | Some(Json::Null) => {}
            Some(Json::Text(hash)) => return Ok(Some(hash.clone())),
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                return Err(AffinityError::MetadataNotText {
                    field: USER_API_KEY_HASH,
                });
            }
        }
    }
    Ok(None)
}

// _get_session_affinity_cache_key: one key per model, caller and session, so callers cannot poison each other
pub fn session_affinity_cache_key(
    model_name: &str,
    session_id: &str,
    request_kwargs: &JsonMap,
) -> Result<String, AffinityError> {
    let caller = user_api_key_hash(request_kwargs)?.unwrap_or_else(|| UNSCOPED_CALLER.to_owned());
    Ok(format!(
        "{SESSION_AFFINITY_CACHE_PREFIX}:{model_name}:{caller}:{session_id}"
    ))
}

// _decision_is_pinnable: a transient cause, a context escalation or an open circuit is not a session decision
#[must_use]
pub fn decision_is_pinnable(decision: Option<&RoutingDecision>) -> bool {
    let Some(found) = decision else {
        return true;
    };
    if let Some(Json::Text(cause)) = found.get(CAUSE)
        && NOT_PINNABLE_CAUSES.contains(&cause.as_str())
    {
        return false;
    }
    if matches!(found.get(CONTEXT_ESCALATED), Some(Json::Bool(true))) {
        return false;
    }
    !matches!(
        found.get(SIGNALS),
        Some(Json::List(signals))
            if signals.iter().any(|signal| {
                matches!(signal, Json::Text(text) if text == CLASSIFIER_CIRCUIT_OPEN_SIGNAL)
            })
    )
}

// the tier a classified decision pinned the request on, when it names one
#[must_use]
pub fn decision_tier(decision: Option<&RoutingDecision>) -> Option<&str> {
    match decision?.get(TIER) {
        Some(Json::Text(tier)) => Some(tier.as_str()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

// _tier_for_model: the most-severe configured built-in tier whose pool contains the model
#[must_use]
pub fn tier_for_model(set: &TierSet, model: &str) -> Option<ComplexityTier> {
    let order = set.tier_names();
    let mut best: Option<(usize, ComplexityTier)> = None;
    for (name, pool) in &set.pools {
        let Some(tier) = ComplexityTier::built_in(name) else {
            continue;
        };
        let Some(position) = order.iter().position(|active| *active == tier.name()) else {
            continue;
        };
        if !pool.models().iter().any(|entry| entry.model_name == model) {
            continue;
        }
        if best.as_ref().is_none_or(|(current, _)| position > *current) {
            best = Some((position, tier));
        }
    }
    best.map(|(_, tier)| tier)
}

// _escalate_tier: the next configured tier above, and a custom tier set has no ladder to climb
pub fn escalate_tier(set: &TierSet, tier: &Tier) -> Result<Tier, TurnOverrideError> {
    if set.definitions.is_some() {
        return Ok(tier.clone());
    }
    let order = set.tier_names();
    let current = tier_severity(set, tier)?;
    let higher = order
        .iter()
        .skip(current.saturating_add(1))
        .find(|name| set.pools.contains_key(**name))
        .and_then(|name| ComplexityTier::built_in(*name));
    Ok(higher.map_or_else(|| tier.clone(), Tier::BuiltIn))
}

// _escalated_pin: a keyword moves a session one tier up, or replays it where it already is at the top
pub fn escalated_pin<R>(
    placement: &TierPlacement<'_>,
    pinned_model: &str,
    tier: Option<&Tier>,
    random: &mut R,
) -> Result<Option<SessionPin>, SessionError>
where
    R: Rng + ?Sized,
{
    let pinned_tier = match tier {
        Some(current) => current.clone(),
        None => match tier_for_model(placement.tiers, pinned_model) {
            Some(built_in) => Tier::BuiltIn(built_in),
            None => return Ok(None),
        },
    };
    let escalated = escalate_tier(placement.tiers, &pinned_tier)?;
    if escalated == pinned_tier {
        return Ok(Some(SessionPin {
            model: pinned_model.to_owned(),
            tier: Some(pinned_tier),
        }));
    }
    let model = pools::model_for_tier(placement, &escalated, random)?;
    let pin_tier = ComplexityTier::built_in(escalated.name()).map(Tier::BuiltIn);
    Ok(Some(SessionPin {
        model,
        tier: pin_tier,
    }))
}

// _newest_turn_ask runs only when the resolved history is a non-empty list
pub(super) fn newest_turn_ask_of(
    resolved: Option<&[ChatMessage]>,
    markers: &[MarkerPair<'_>],
) -> Result<Option<ExtractedAsk>, ClassifierTextError> {
    match resolved.filter(|messages| !messages.is_empty()) {
        Some(messages) => newest_turn_ask(messages, markers),
        None => Ok(None),
    }
}

// the direct _pin_model_for_tier call an escalated pin makes: a fixed model over the tier's own pool
pub(super) async fn pinned_model_for_tier(
    placement: &TierPlacement<'_>,
    tier: &Tier,
    model: &str,
    request_kwargs: &mut JsonMap,
) -> Result<String, SessionError> {
    let pools = pools::tier_pools(placement.tiers);
    let candidates = pools.get(tier.name()).cloned().unwrap_or_default();
    let selection = Selection {
        model,
        candidates: &candidates,
    };
    let pinned = pin_model_for_tier(placement, tier, &selection, request_kwargs, None).await?;
    Ok(pinned)
}

// _build_routing_decision's tier_label: only the built-in set carries display labels
pub(super) fn tier_label<'set>(set: &'set TierSet, tier: Option<&Tier>) -> Option<&'set str> {
    let named = tier?;
    if set.definitions.is_some() {
        return None;
    }
    let built_in = ComplexityTier::built_in(named.name())?;
    Some(label_for(&set.labels, built_in))
}
