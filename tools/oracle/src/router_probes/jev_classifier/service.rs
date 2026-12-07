use std::collections::BTreeMap;
use std::fmt::Display;
use std::str::FromStr as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use betterlite_config::sections::complexity_scoring as scoring_section;
use betterlite_config::sections::jev_classifier as section;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::decisions::systemone::{DecisionAnswer, DecisionsResponse, DecisionsUsage};
use betterlite_models::decisions::TokenCount;
use betterlite_router::classifier_context::settings::ContextSettings;
use betterlite_router::complexity_scoring::classify::Scorer;
use betterlite_router::complexity_scoring::config as scoring_config;
use betterlite_router::jev_classifier::logging::JevResponseObserver;
use betterlite_router::jev_classifier::service::{JevClassifierService, JevServiceDeps};
use betterlite_router::jev_classifier::settings::{Settings, SettingsInputs};
use betterlite_router::jev_classifier::transport::{JevHttpCall, JevHttpReply, JevTransportError};
use betterlite_router::tier_definitions::checks::ClassifierFallback;
use betterlite_router::tier_definitions::model::{
    TierDefinition, TierModelEntry, TierPool, TierSet,
};
use indexmap::IndexMap;
use secrecy::SecretString;
use serde_json::Number;

use super::{Definition, Payload, Reply};
use crate::router_probes::error::OperationError;

// the service over the caller's scripted replies and a millisecond clock the probe advances by hand
pub(super) fn service(
    payload: &Payload,
    observer: Arc<dyn JevResponseObserver>,
    clock: Arc<AtomicU64>,
) -> Result<JevClassifierService, OperationError> {
    let scoring = scoring_config::Config::resolve(&scoring_section::Config::default())
        .map_err(|error| invalid(&error))?;
    let scorer = Scorer::new(scoring).map_err(|error| invalid(&error))?;
    let classifier = classifier_config(payload)?;
    let tiers = tier_set(payload);
    let environment_key = payload
        .env_api_key
        .as_deref()
        .map(|key| SecretString::from(key.to_owned()));
    let settings = Settings::resolve(&SettingsInputs {
        classifier: &classifier,
        tiers: &tiers,
        classifier_fallback: ClassifierFallback::Heuristic,
        context: ContextSettings::default(),
        typesafe_api_key: environment_key.as_ref(),
        typesafe_api_base: payload.env_api_base.as_deref(),
    })
    .map_err(|error| invalid(&error))?;
    // the breaker compares seconds, and the probe's clock counts milliseconds
    let wall_clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(move || {
        let millis = clock.load(Ordering::SeqCst);
        f64::from(u32::try_from(millis).unwrap_or(u32::MAX)).mul_add(0.001_f64, 0.0_f64)
    });
    Ok(JevClassifierService::new(
        settings,
        JevServiceDeps {
            scorer,
            catalog: BundledCatalog::default().get(),
            observer: Some(observer),
            clock: wall_clock,
        },
    ))
}

fn classifier_config(payload: &Payload) -> Result<section::Config, OperationError> {
    Ok(section::Config {
        deployment_name: payload.deployment_name.clone(),
        model: payload.model.clone(),
        api_key: payload
            .api_key
            .as_deref()
            .map(|key| SecretString::from(key.to_owned())),
        api_base: payload.api_base.clone(),
        timeout_ms: i64::try_from(payload.timeout_ms).map_err(|error| invalid(&error))?,
        instructions: payload.instructions.clone(),
        circuit_breaker_enabled: payload.circuit_breaker_enabled,
        circuit_breaker_cooldown_seconds: cooldown_seconds(payload)?,
    })
}

// the probe writes the cooldown in milliseconds in both languages, and the config takes seconds
fn cooldown_seconds(payload: &Payload) -> Result<f64, OperationError> {
    let millis = payload
        .cooldown_millis
        .parse::<f64>()
        .map_err(|_error| OperationError::InvalidRequest {
            message: format!("{:?} is not a number", payload.cooldown_millis),
        })?;
    Ok(millis.mul_add(0.001_f64, 0.0_f64))
}

// the caller's ladder: the custom definitions or none, and one pool per named tier
fn tier_set(payload: &Payload) -> TierSet {
    TierSet {
        definitions: payload.tier_definitions.as_ref().map(definitions),
        pools: pools(&payload.tiers),
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: payload.fallback_tier.clone(),
    }
}

fn definitions(definitions: &[Definition]) -> Vec<TierDefinition> {
    definitions
        .iter()
        .map(|definition| TierDefinition {
            name: definition.name.clone(),
            description: definition.description.clone(),
        })
        .collect()
}

fn pools(tiers: &BTreeMap<String, Vec<String>>) -> BTreeMap<String, TierPool> {
    tiers
        .iter()
        .map(|(name, models)| {
            let entries = models
                .iter()
                .map(|model| TierModelEntry {
                    model_name: model.clone(),
                    params: IndexMap::new(),
                })
                .collect();
            (name.clone(), TierPool::Pool(entries))
        })
        .collect()
}

// HttpJevClassifierClient's response: a status, the encoded body and the URL it answered from
pub(super) fn http_reply(reply: &Reply, call: &JevHttpCall) -> JevHttpReply {
    JevHttpReply {
        status: reply.status,
        body: padded(reply),
        url: call.url.clone(),
    }
}

// a reply padded to a byte count, so a case can reach the parser's bound exactly
fn padded(reply: &Reply) -> Vec<u8> {
    let mut body = reply
        .body
        .as_ref()
        .map_or_else(Vec::new, |body| body.clone().into_bytes());
    if let Some(target) = reply.pad_to_bytes
        && body.len() < target
    {
        body.resize(target, b' ');
    }
    body
}

// RouterJevClassifierClient's DecisionsResponse, its hidden params carrying the deployment's cost
pub(super) fn decisions_reply(reply: &Reply) -> Result<DecisionsResponse, JevTransportError> {
    let Some(choice) = reply.choice.as_ref() else {
        return Err(JevTransportError::Failed {
            message: "the scripted deployment returned no tier".to_owned(),
        });
    };
    let probabilities = reply
        .probabilities
        .iter()
        .map(|(label, probability)| Ok((label.clone(), number(probability)?)))
        .collect::<Result<IndexMap<String, Number>, JevTransportError>>()?;
    let answer = DecisionAnswer::Choice {
        choice: choice.clone(),
        confidence: number(reply.confidence.as_deref().unwrap_or("0"))?,
        probabilities,
        extra: IndexMap::new(),
    };
    let mut hidden_params = IndexMap::new();
    if let Some(cost) = &reply.cost {
        hidden_params.insert("response_cost".to_owned(), Json::Number(number(cost)?));
    }
    if let Some(provider) = &reply.provider {
        hidden_params.insert(
            "custom_llm_provider".to_owned(),
            Json::Text(provider.clone()),
        );
    }
    Ok(DecisionsResponse {
        model: reply.model.clone(),
        answers: IndexMap::from([("tier".to_owned(), answer)]),
        usage: usage(reply)?,
        hidden_params,
        extra: IndexMap::new(),
    })
}

// absent token counts read as zero, and absent usage as none, as DecisionsUsage declares them
fn usage(reply: &Reply) -> Result<Option<DecisionsUsage>, JevTransportError> {
    let Some(input) = reply.input_tokens else {
        return Ok(None);
    };
    let output = reply.output_tokens.unwrap_or(0);
    Ok(Some(DecisionsUsage {
        input_tokens: TokenCount(Number::from(input)),
        output_tokens: TokenCount(Number::from(output)),
        ..DecisionsUsage::default()
    }))
}

fn number(text: &str) -> Result<Number, JevTransportError> {
    Number::from_str(text).map_err(|_error| JevTransportError::Failed {
        message: format!("{text:?} is not a number"),
    })
}

pub(super) fn invalid(error: &dyn Display) -> OperationError {
    OperationError::InvalidRequest {
        message: error.to_string(),
    }
}
