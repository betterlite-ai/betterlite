use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_params::base::UnreachableFallback;
use betterlite_config::sections::guardrail_params::decision_check::{
    DecisionCheckAction, DecisionModelCheck,
};
use betterlite_models::decisions::openai::DecisionAnswer;
use serde::Serialize;

use super::init::DecisionModelArgs;

#[derive(Debug, Serialize)]
pub(super) struct Verdict<'check> {
    pub(super) name: &'check str,
    pub(super) probability: Option<f64>,
    threshold: f64,
    pub(super) action: DecisionCheckAction,
    pub(super) flagged: bool,
    pub(super) reason: Option<&'static str>,
}

#[derive(Default)]
struct Score {
    probability: Option<f64>,
    missing: usize,
}

pub(super) struct Scores<'checks> {
    calls: usize,
    entries: Vec<(&'checks DecisionModelCheck, Score)>,
}

impl<'checks> Scores<'checks> {
    pub(super) fn new(checks: &'checks [DecisionModelCheck]) -> Self {
        let entries = checks
            .iter()
            .map(|check| (check, Score::default()))
            .collect();
        Self { calls: 0, entries }
    }

    pub(super) fn add(&mut self, answers: &[DecisionAnswer]) {
        self.calls = self.calls.saturating_add(1);
        // LiteLLM indexes each response by name before checking its type, so the last answer wins.
        let by_name: BTreeMap<_, _> = answers
            .iter()
            .map(|answer| match answer {
                DecisionAnswer::Predicate { name, probability } => {
                    (name.as_deref(), probability.as_f64())
                }
                DecisionAnswer::Refusal { name }
                | DecisionAnswer::Score { name, .. }
                | DecisionAnswer::Choice { name, .. } => (name.as_deref(), None),
            })
            .collect();
        for (check, score) in &mut self.entries {
            if let Some(Some(probability)) = by_name.get(&Some(check.name.as_str())) {
                score.probability = Some(
                    score
                        .probability
                        .map_or(*probability, |previous| previous.max(*probability)),
                );
            } else {
                score.missing = score.missing.saturating_add(1);
            }
        }
    }

    pub(super) fn verdicts(&self, args: &DecisionModelArgs) -> Vec<Verdict<'checks>> {
        if self.calls == 0 {
            return Vec::new();
        }
        self.entries.iter().map(|(check, score)| {
            let missing = score.missing != 0;
            if missing {
                tracing::warn!(
                    "decision_model guardrail {}: check '{}' got no predicate answer in {} of {} decisions calls",
                    args.guardrail_name, check.name, score.missing, self.calls
                );
            }
            let closed = missing && check.action == DecisionCheckAction::Block
                && args.unreachable_fallback == UnreachableFallback::FailClosed;
            Verdict {
                name: &check.name,
                probability: score.probability,
                threshold: check.threshold,
                action: check.action,
                flagged: closed || score.probability.is_some_and(|value| value >= check.threshold),
                reason: missing.then_some("no_answer"),
            }
        }).collect()
    }
}
