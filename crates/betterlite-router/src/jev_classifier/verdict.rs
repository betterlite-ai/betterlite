use std::time::SystemTime;

use indexmap::IndexMap;
use rust_decimal::Decimal;

use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::complexity_scoring::tier::Tier;
use crate::llm_classifier::outcome::{Classification, ClassifierOutcome};
use crate::llm_classifier::service::ClassifierRequest;
use crate::tier_definitions::model::TierSet;

use super::dispatch::deployment_verdict;
use super::logging::JevLogRecord;
use super::service::{Attempt, JevClassifierService, Outbound};
use super::transport::{JevHttpReply, JevReply, JevTransportError};
use super::wire::{JevSystemOneRequest, JevSystemOneResponse, parse_verdict};

// jev_classifier.py's JevVerdict: what the chosen answer said, for downstream attribution
#[derive(Debug, Clone, PartialEq)]
pub struct JevVerdict {
    pub label: String,
    pub probabilities: IndexMap<String, f64>,
    pub confidence: f64,
    pub model: String,
    pub cost: Option<Decimal>,
    pub provider: &'static str,
}

// ClassificationOutcome plus the JevVerdict Python attaches to a successful verdict
#[derive(Debug, Clone, PartialEq)]
pub struct JevClassification {
    pub outcome: ClassifierOutcome,
    pub verdict: Option<JevVerdict>,
}

// one transport call; its reply is attributed, logged and validated here, never by the transport
pub(super) async fn evaluate(
    service: &JevClassifierService,
    call: &Outbound,
    request: &ClassifierRequest<'_>,
) -> Attempt {
    let started_at = SystemTime::now();
    let reply = match service.transport.call(call.borrow()).await {
        Ok(reply) => reply,
        Err(JevTransportError::Timeout) => return Attempt::TimedOut,
        Err(JevTransportError::Failed { .. } | JevTransportError::Unsupported { .. }) => {
            return Attempt::Failed;
        }
    };
    let window = CallWindow {
        start: started_at,
        end: SystemTime::now(),
    };
    match (call, reply) {
        (Outbound::Decisions(_), JevReply::Decisions(response)) => {
            classified(service, deployment_verdict(&response).as_ref(), true)
        }
        (Outbound::Http(http), JevReply::Http(response)) => {
            http_reply(service, &http.request, &response, request, window)
        }
        (Outbound::Decisions(_), JevReply::Http(_))
        | (Outbound::Http(_), JevReply::Decisions(_)) => Attempt::Failed,
    }
}

// the transport call's captured instants, for the Jev log record's latency
#[derive(Clone, Copy)]
struct CallWindow {
    start: SystemTime,
    end: SystemTime,
}

// raise_for_status, then _log_response, whose failure is swallowed before the body is parsed
fn http_reply(
    service: &JevClassifierService,
    request: &JevSystemOneRequest,
    reply: &JevHttpReply,
    parent: &ClassifierRequest<'_>,
    window: CallWindow,
) -> Attempt {
    if !(200_u16..300_u16).contains(&reply.status) {
        return Attempt::Failed;
    }
    if let Some(observer) = service.observer.as_ref()
        && let Ok(record) = JevLogRecord::new(
            request,
            reply,
            parent.request_kwargs,
            window.start,
            window.end,
        )
    {
        let _logged = observer.observe(&record);
    }
    classified(service, parse_verdict(&reply.body).ok().as_ref(), false)
}

// the verdict extraction that turns a parsed response into the tier, signals and attribution
fn classified(
    service: &JevClassifierService,
    parsed: Option<&JevSystemOneResponse>,
    deployed: bool,
) -> Attempt {
    let Some((classification, verdict)) =
        parsed.and_then(|response| success(service, response, deployed))
    else {
        return Attempt::Failed;
    };
    Attempt::Verdict(Box::new(JevClassification {
        outcome: ClassifierOutcome::Classified(classification),
        verdict: Some(verdict),
    }))
}

// the answer must name a configured tier that still has models, or _jev_classifier_outcome raises
fn success(
    service: &JevClassifierService,
    response: &JevSystemOneResponse,
    deployed: bool,
) -> Option<(Classification, JevVerdict)> {
    let answer = response.answers.get("tier")?;
    let tier = service
        .settings
        .tier_set
        .resolve_classified_tier(&answer.choice)?;
    if !tier_has_models(service, tier.name()) {
        return None;
    }
    let model = response
        .model
        .clone()
        .unwrap_or_else(|| service.settings.model.clone());
    let cost = if deployed {
        response.classifier_cost
    } else {
        super::cost::jev_classifier_cost(
            response,
            &service.settings.model,
            &service.model_cost.load().catalog,
        )
    };
    let verdict = JevVerdict {
        label: answer.choice.clone(),
        probabilities: answer.probabilities.clone(),
        confidence: answer.confidence,
        model,
        cost,
        provider: "typesafe",
    };
    let classification = classification(tier, &verdict);
    Some((classification, verdict))
}

// _tier_pools().get(tier_name): a tier with no configured models cannot be routed to
fn tier_has_models(service: &JevClassifierService, tier: &str) -> bool {
    service
        .settings
        .tier_set
        .pools
        .get(tier)
        .is_some_and(|pool| !pool.is_empty())
}

// _jev_classifier_outcome's signals: the tier name, the confidence, then every probability
fn classification(tier: Tier, verdict: &JevVerdict) -> Classification {
    let mut signals = Vec::with_capacity(verdict.probabilities.len().saturating_add(2));
    signals.push(format!("jev-classifier:{}", tier.name()));
    signals.push(format!("jev-confidence={:.6}", verdict.confidence));
    for (label, probability) in &verdict.probabilities {
        signals.push(format!("tier-probability:{label}={probability:.6}"));
    }
    Classification {
        tier,
        score: None,
        signals,
        cause: RoutingDecisionCause::JevClassifier,
        classifier_cost: verdict.cost,
    }
}

// _JEV_TIER_CRITERIA: the built-in bullet each tier name stands for
fn criterion(name: &str) -> Option<&'static str> {
    match name.to_uppercase().as_str() {
        "NON_REASONING" => {
            Some("Relaying, reformatting, or extracting stated information without judgment")
        }
        "SIMPLE" => Some("Greetings, chitchat, or short factual lookups with known answers"),
        "MEDIUM" => {
            Some("Everyday requests needing explanation, light reasoning, or minor technical work")
        }
        "COMPLEX" => {
            Some("Non-trivial code, architecture, multi-step work, or specialized domain depth")
        }
        "REASONING" => {
            Some("Open-ended analysis, proofs, tradeoffs, or tasks requiring careful thought")
        }
        _ => None,
    }
}

// the tier rubric _jev_classifier_outcome sends: descriptions, else the built-in criterion, else the name
pub(super) fn criteria(tiers: &TierSet) -> IndexMap<String, String> {
    tiers.definitions.as_ref().map_or_else(
        || {
            tiers
                .labeled_tiers()
                .into_iter()
                .map(|(tier, label)| {
                    let text = criterion(tier.name())
                        .map_or_else(|| tier.name().to_owned(), str::to_owned);
                    (label.to_owned(), text)
                })
                .collect()
        },
        |definitions| {
            definitions
                .iter()
                .map(|definition| {
                    let fallback = criterion(&definition.name)
                        .map_or_else(|| definition.name.clone(), str::to_owned);
                    (
                        definition.name.clone(),
                        definition.description.clone().unwrap_or(fallback),
                    )
                })
                .collect()
        },
    )
}
