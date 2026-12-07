use std::time::SystemTime;

use indexmap::IndexMap;
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive as _;

use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::complexity_scoring::tier::Tier;
use crate::llm_classifier::outcome::{Classification, ClassifierOutcome};
use crate::llm_classifier::service::ClassifierRequest;
use crate::tier_definitions::model::TierSet;

use super::dispatch::deployment_verdict;
use super::logging::JevLogRecord;
use super::service::{Attempt, JevClassifierService, Outbound};
use super::transport::{JevHttpReply, JevReply, JevTransport, JevTransportError};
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
    transport: &mut dyn JevTransport,
) -> Attempt {
    let started_at = SystemTime::now();
    let reply = match transport.call(call.borrow()).await {
        Ok(reply) => reply,
        Err(JevTransportError::Timeout) => return Attempt::Failed { is_timeout: true },
        Err(JevTransportError::Failed { .. } | JevTransportError::Unsupported { .. }) => {
            return Attempt::Failed { is_timeout: false };
        }
    };
    let finished_at = SystemTime::now();
    match (call, reply) {
        (Outbound::Decisions(_), JevReply::Decisions(response)) => {
            service.classified(deployment_verdict(&response), true)
        }
        (Outbound::Http(http), JevReply::Http(reply)) => {
            service.http_reply(http, &reply, request, started_at, finished_at)
        }
        (Outbound::Decisions(_), JevReply::Http(_)) | (Outbound::Http(_), JevReply::Decisions(_)) => {
            Attempt::Failed { is_timeout: false }
        }
    }
}

impl JevClassifierService {
    // raise_for_status, then _log_response, whose failure is swallowed before the body is parsed
    fn http_reply(
        &self,
        request: &JevSystemOneRequest,
        reply: &JevHttpReply,
        parent: &ClassifierRequest<'_>,
        started_at: SystemTime,
        finished_at: SystemTime,
    ) -> Attempt {
        if !(200_u16..300_u16).contains(&reply.status) {
            return Attempt::Failed { is_timeout: false };
        }
        if let Some(observer) = self.observer.as_ref()
            && let Ok(record) =
                JevLogRecord::new(request, reply, parent.request_kwargs, started_at, finished_at)
        {
            let _logged = observer.observe(&record);
        }
        self.classified(parse_verdict(&reply.body).ok(), false)
    }

    // the verdict extraction that turns a parsed response into the tier, signals and attribution
    fn classified(&self, parsed: Option<JevSystemOneResponse>, deployed: bool) -> Attempt {
        let Some((classification, verdict)) = parsed
            .as_ref()
            .and_then(|response| self.success(response, deployed))
        else {
            return Attempt::Failed { is_timeout: false };
        };
        Attempt::Verdict(Box::new(JevClassification {
            outcome: ClassifierOutcome::Classified(classification),
            verdict: Some(verdict),
        }))
    }

    // the answer must name a configured tier that still has models, or _jev_classifier_outcome raises
    fn success(
        &self,
        response: &JevSystemOneResponse,
        deployed: bool,
    ) -> Option<(Classification, JevVerdict)> {
        let answer = response.answers.get("tier")?;
        let tier = self
            .settings
            .tier_set
            .resolve_classified_tier(&answer.choice)?;
        if !self.tier_has_models(tier.name()) {
            return None;
        }
        let model = response
            .model
            .clone()
            .unwrap_or_else(|| self.settings.model.clone());
        let cost = if deployed {
            response.classifier_cost.and_then(Decimal::from_f64)
        } else {
            super::cost::jev_classifier_cost(response, &self.settings.model, &self.catalog)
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
    fn tier_has_models(&self, tier: &str) -> bool {
        self.settings
            .tier_set
            .pools
            .get(tier)
            .is_some_and(|pool| !pool.is_empty())
    }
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
    match &tiers.definitions {
        Some(definitions) => definitions
            .iter()
            .map(|definition| {
                let fallback =
                    criterion(&definition.name).map_or_else(|| definition.name.clone(), str::to_owned);
                (
                    definition.name.clone(),
                    definition.description.clone().unwrap_or(fallback),
                )
            })
            .collect(),
        None => tiers
            .labeled_tiers()
            .into_iter()
            .map(|(tier, label)| {
                let text =
                    criterion(tier.name()).map_or_else(|| tier.name().to_owned(), str::to_owned);
                (label.to_owned(), text)
            })
            .collect(),
    }
}
