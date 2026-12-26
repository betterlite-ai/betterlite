use async_trait::async_trait;
use betterlite_config::sections::complexity_turn_overrides::KeywordMatching;
use betterlite_models::decisions::Json;

use crate::classifier_context::images::{ClassifierGate, image_parts};
use crate::classifier_message_text::asks::{current_ask_and_system_prompt, newest_turn_ask};
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::complexity_sessions::ports::ClassifyRequest;
use crate::complexity_turn_overrides::housekeeping::{
    cheapest_configured_tier, matched_housekeeping_sentinel,
};
use crate::complexity_turn_overrides::keywords::{KeywordOverride, matched_escalation_keyword};
use crate::complexity_turn_overrides::plan::{
    apply_plan_mode_floor, matched_plan_mode_signal, plan_mode_floor, plan_mode_floor_is_top_tier,
};
use crate::complexity_turn_overrides::semantic::SemanticKeywordIndex;
use crate::complexity_turn_overrides::stall::detect_stalled_task;
use crate::llm_classifier::outcome::Classification;
use crate::llm_classifier::service::ClassifierRequest;
use crate::semantic_router::service::{CallerContext, RouteEmbedder};

use super::route::{metadata, plugin_messages};
use super::{
    Cause, Classifier, Forecasts, JsonMap, Observations, Outcome, Pipeline, PipelineError,
    PluginMessages, SessionTurn as _,
};
use crate::compaction_state::{SharedCompactionState, compaction_pending};

#[async_trait]
pub trait Semantic: Send + Sync {
    async fn lookup(&self, ask: &str, caller: &CallerContext) -> Option<Tier>;
}

#[async_trait]
impl<E: RouteEmbedder + 'static> Semantic for SemanticKeywordIndex<E> {
    async fn lookup(&self, ask: &str, caller: &CallerContext) -> Option<Tier> {
        self.tier_override(ask, caller).await
    }
}

#[derive(Default)]
pub(super) struct Turn {
    pub prompt: String,
    pub matched: Option<String>,
    pub sentinel: Option<String>,
    pub floor: Option<Tier>,
    pub escalation: Option<String>,
    pub escalated: bool,
    pub floored: bool,
}

fn forced(tier: Tier, cause: Cause) -> Outcome {
    let classification = Classification {
        tier,
        cause,
        score: None,
        signals: Vec::new(),
        classifier_cost: None,
    };
    Outcome {
        classification,
        model: None,
        forecasts: Forecasts::default(),
    }
}

impl Turn {
    pub(super) async fn classify(
        &mut self,
        pipeline: &Pipeline<'_>,
        request: &ClassifyRequest<'_>,
        observations: &Observations<'_>,
    ) -> Result<Outcome, PipelineError> {
        let markers = pipeline.gates.markers(request.request_kwargs);
        let messages = request.resolved_messages.unwrap_or_default();
        let (current, system) = current_ask_and_system_prompt(messages, &markers)?;
        if current.is_none() && !has_images(pipeline, request)? {
            return Ok(forced(
                Tier::BuiltIn(ComplexityTier::Medium),
                Cause::DefaultFallback,
            ));
        }
        self.prompt = current.map(|ask| ask.text).unwrap_or_default();
        let newest = newest_turn_ask(messages, &markers)?.map(|ask| ask.text);
        self.escalation = newest.as_deref().and_then(|ask| {
            matched_escalation_keyword(
                pipeline.gates.turn_settings,
                pipeline.gates.placement.tiers,
                ask,
            )
        });
        if let Some(answer) = self.plan(pipeline, request)? {
            return Ok(answer);
        }
        if let Some(answer) = self
            .override_tier(pipeline, newest.as_deref(), &observations.caller)
            .await?
        {
            return Ok(answer);
        }
        let input = ClassifierRequest {
            prompt: &self.prompt,
            system_prompt: system.as_ref().map(|value| value.text.as_str()),
            messages,
            markers: &markers,
            request_kwargs: Some(request.request_kwargs),
            encrypted_task: observations.encrypted_task,
        };
        classify_prompt(&pipeline.classifier, &input, request, observations).await
    }

    pub(super) fn adjust(
        &mut self,
        pipeline: &Pipeline<'_>,
        answer: &mut Classification,
        request: &ClassifyRequest<'_>,
    ) -> Result<(), PipelineError> {
        let settings = pipeline.gates.turn_settings;
        let messages = request.resolved_messages.unwrap_or_default();
        if matches!(answer.cause, Cause::DefaultFallback | Cause::PlanMode) {
            return Ok(());
        }
        let stalled = if settings.stall_escalation_enabled {
            let rows: Vec<Json> = serde_json::from_value(serde_json::to_value(messages)?)?;
            detect_stalled_task(
                Some(&rows),
                settings.stall_escalation_window,
                settings.stall_repeat_threshold,
            )
        } else {
            false
        };
        self.raise(pipeline, answer, stalled)
    }

    fn plan(
        &mut self,
        pipeline: &Pipeline<'_>,
        request: &ClassifyRequest<'_>,
    ) -> Result<Option<Outcome>, PipelineError> {
        let settings = pipeline.gates.turn_settings;
        let tiers = pipeline.gates.placement.tiers;
        self.sentinel = matched_plan_mode_signal(
            settings,
            Some(request.request_kwargs),
            request.resolved_messages,
        )?;
        if self.sentinel.is_some() {
            self.floor = plan_mode_floor(settings, tiers)?;
            if let Some(top) = &self.floor
                && plan_mode_floor_is_top_tier(settings, tiers)?
            {
                self.matched.clone_from(&self.sentinel);
                return Ok(Some(forced(top.clone(), Cause::PlanMode)));
            }
        }
        Ok(None)
    }

    async fn override_tier(
        &mut self,
        pipeline: &Pipeline<'_>,
        newest: Option<&str>,
        caller: &CallerContext,
    ) -> Result<Option<Outcome>, PipelineError> {
        let settings = pipeline.gates.turn_settings;
        let (keyword, cause) = match settings.keyword_matching {
            KeywordMatching::Lexical => (
                pipeline.lexical.matches(&self.prompt),
                Cause::LiteralKeywordMatch,
            ),
            KeywordMatching::Semantic => {
                let matched = if let Some(index) = pipeline.semantic
                    && !settings.keyword_tier_rules.is_empty()
                {
                    index.lookup(&self.prompt, caller).await
                } else {
                    None
                };
                (
                    matched.map(|tier| KeywordOverride {
                        tier,
                        matched_keyword: None,
                    }),
                    Cause::SemanticKeywordMatch,
                )
            }
        };
        if let Some(rule) = keyword {
            self.matched = rule.matched_keyword;
            return Ok(Some(forced(rule.tier, cause)));
        }
        if let Some(title) = matched_housekeeping_sentinel(settings, newest)
            && let Some(tier) = cheapest_configured_tier(pipeline.gates.placement.tiers)?
        {
            self.matched = Some(title);
            let mut answer = forced(tier, Cause::Housekeeping);
            let signals = &mut answer.classification.signals;
            signals.push("housekeeping".to_owned());
            return Ok(Some(answer));
        }
        Ok(None)
    }

    fn raise(
        &mut self,
        pipeline: &Pipeline<'_>,
        answer: &mut Classification,
        stalled: bool,
    ) -> Result<(), PipelineError> {
        let gates = pipeline.gates;
        let keyword = matches!(
            answer.cause,
            Cause::LiteralKeywordMatch | Cause::SemanticKeywordMatch
        );
        if self.escalation.is_some() {
            let bumped = gates.escalate(&answer.tier)?;
            self.escalated = bumped != answer.tier;
            answer.tier = bumped;
            if self.escalated && !keyword {
                answer.signals.push("escalation".to_owned());
            }
        }
        if stalled {
            answer.tier = gates.escalate(&answer.tier)?;
            answer.signals.push("stall_escalation".to_owned());
        }
        if self.floor.is_none() {
            return Ok(());
        }
        let tier = apply_plan_mode_floor(
            gates.turn_settings,
            gates.placement.tiers,
            answer.tier.clone(),
        )?;
        if tier != answer.tier {
            self.floored = true;
            self.matched.clone_from(&self.sentinel);
            answer.tier = tier;
            if !keyword {
                answer.signals.push("plan_mode_floor".to_owned());
            }
        }
        Ok(())
    }
}

fn has_images(
    pipeline: &Pipeline<'_>,
    request: &ClassifyRequest<'_>,
) -> Result<bool, PipelineError> {
    let gate = if pipeline.gates.turn_settings.classifier_type.uses_llm() {
        ClassifierGate::CallsLlm
    } else {
        ClassifierGate::DoesNotCallLlm
    };
    Ok(!image_parts(
        request.resolved_messages.unwrap_or_default(),
        gate,
        pipeline.vision,
    )?
    .is_empty())
}

async fn classify_prompt(
    classifier: &Classifier<'_>,
    input: &ClassifierRequest<'_>,
    request: &ClassifyRequest<'_>,
    observations: &Observations<'_>,
) -> Result<Outcome, PipelineError> {
    let (body, fields) = if matches!(classifier, Classifier::Custom(_)) {
        let structured = observations.resolve(request.messages, request.request_kwargs)?;
        (plugin_messages(request, &structured)?, metadata(request))
    } else {
        (PluginMessages::default(), JsonMap::new())
    };
    classifier.aclassify(input, body, fields).await
}

pub trait PendingCompaction: Sync {
    fn pending(&self, kwargs: &JsonMap) -> bool;
}

impl<S: Send> PendingCompaction for SharedCompactionState<S> {
    fn pending(&self, kwargs: &JsonMap) -> bool {
        compaction_pending(Some(self), kwargs)
    }
}
