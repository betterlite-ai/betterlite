use betterlite_anthropic::cache_aware_routing::services::MinimumCacheTokens;
use betterlite_anthropic::cache_plan::{UnsupportedCachePlan, parse_cache_plan};
use betterlite_anthropic::cache_prediction_targets::counting::{
    PromptCount, PromptTokenCounter, TokenCounter as PlanTokenCounter, count_prompt_tokens,
};
use betterlite_anthropic::cache_prediction_targets::headers::supported_prediction_headers;
use betterlite_anthropic::cache_prediction_targets::messages_url::MessagesUrl;
use betterlite_anthropic::cache_prediction_targets::plan_counting::{
    ThinkingCacheSupport, count_cache_plan,
};
use betterlite_anthropic::cache_prediction_targets::target::{NativePredictionTarget, WireRequest};
use betterlite_anthropic::count_tokens::handler::CountTokensTransport;
use betterlite_models::baseline_history::cache_plan::CountedPromptCachePlan;
use betterlite_models::baseline_history::usage::Usage;
use betterlite_models::decisions::Json;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::time::timeout;

use super::{
    BaselineRouter, COUNT_TIMEOUT, COUNT_TTL_SECONDS, Clock, Collector, MAX_COUNTS, TokenCounter,
};
use crate::routing_baselines::digest::canonical_sha256;

impl<Transport, Builder> TokenCounter for PromptTokenCounter<'_, Transport, Builder>
where
    Transport: CountTokensTransport,
    Builder: MessagesUrl,
{
    async fn count(
        &self,
        model: &str,
        api_key: &SecretString,
        body: &Json,
        api_base: &str,
    ) -> Option<i64> {
        let call = PromptCount {
            model,
            api_key,
            body,
            api_base: Some(api_base),
        };
        count_prompt_tokens(self.handler, self.messages_url, &call).await
    }
}

// LiteLLM's token_counter closure: the plan's counts all route through the collector's memo.
struct PlanCounter<'run, C, R, T, S, M> {
    collector: &'run Collector<C, R, T, S, M>,
    target: &'run NativePredictionTarget,
}

impl<C, R, T, S, M> PlanTokenCounter for PlanCounter<'_, C, R, T, S, M>
where
    C: Clock,
    R: BaselineRouter,
    T: TokenCounter,
    S: ThinkingCacheSupport,
    M: MinimumCacheTokens,
{
    async fn count(&self, _model: &str, _api_key: &SecretString, body: &Json) -> Option<i64> {
        self.collector.count(self.target, body).await
    }
}

fn reason_name(plan: UnsupportedCachePlan) -> String {
    let reason = match plan {
        UnsupportedCachePlan::UnsupportedPromptShape => "unsupported_prompt_shape",
        UnsupportedCachePlan::ConflictingCacheTtl => "conflicting_cache_ttl",
        UnsupportedCachePlan::TooManyCacheBreakpoints => "too_many_cache_breakpoints",
        UnsupportedCachePlan::InvalidCacheTtlOrder => "invalid_cache_ttl_order",
        UnsupportedCachePlan::UnsupportedThinkingCache => "unsupported_thinking_cache_semantics",
        UnsupportedCachePlan::TokenCountUnavailable => "token_count_unavailable",
        UnsupportedCachePlan::InconsistentPrefixTokenCount => "inconsistent_prefix_token_count",
    };
    reason.to_owned()
}

impl<C, R, T, S, M> Collector<C, R, T, S, M>
where
    C: Clock,
    R: BaselineRouter,
    T: TokenCounter,
    S: ThinkingCacheSupport,
    M: MinimumCacheTokens,
{
    pub(super) async fn plan(
        &self,
        target: &NativePredictionTarget,
        wire: &WireRequest<'_>,
        body: &str,
        usage: Option<&Usage>,
    ) -> (Option<CountedPromptCachePlan>, Option<String>) {
        if !supported_prediction_headers(wire.headers) {
            return (None, Some("unsupported_request_headers".to_owned()));
        }
        let cache_plan = match parse_cache_plan(body) {
            Ok(parsed) => parsed,
            Err(reason) => return (None, Some(reason_name(reason))),
        };
        let details = usage.and_then(|metrics| metrics.prompt_tokens_details.as_ref());
        let implicit = details.is_some_and(|prompt| {
            prompt
                .cached_tokens
                .unwrap_or(0)
                .saturating_add(prompt.cache_creation_tokens.unwrap_or(0))
                != 0
        });
        if cache_plan.breakpoints.is_empty() && implicit {
            return (None, Some("implicit_cache_without_breakpoints".to_owned()));
        }
        let counter = PlanCounter {
            collector: self,
            target,
        };
        let outcome = timeout(
            COUNT_TIMEOUT,
            count_cache_plan(
                &target.model,
                &target.api_key,
                &cache_plan,
                &counter,
                &self.thinking,
            ),
        )
        .await;
        match outcome {
            Ok(Ok(tokens)) => (Some(tokens), None),
            Ok(Err(reason)) => (None, Some(reason_name(reason))),
            Err(_elapsed) => (None, Some("token_count_timeout".to_owned())),
        }
    }

    // _count: one memoized count per provider recipient and body, bounded in age and in size.
    #[must_use]
    pub async fn count(&self, target: &NativePredictionTarget, body: &Json) -> Option<i64> {
        let key = canonical_sha256(&Json::List(vec![
            Json::Text(target.model.clone()),
            Json::Text(target.api_key.expose_secret().to_owned()),
            Json::Text(target.api_base.clone()),
            body.clone(),
        ]));
        let now = self.clock.now();
        if let Some(tokens) = self.cached(&key, now) {
            return Some(tokens);
        }
        let permit = self.slots.acquire().await.ok()?;
        let counted = self
            .counter
            .count(&target.model, &target.api_key, body, &target.api_base)
            .await;
        drop(permit);
        let tokens = counted.filter(|value| *value >= 0)?;
        self.retain(&key, tokens, COUNT_TTL_SECONDS.mul_add(1.0, now), now);
        Some(tokens)
    }

    fn cached(&self, key: &str, now: f64) -> Option<i64> {
        let counts = self.counts.lock().ok()?;
        let (tokens, expires_at) = counts.get(key)?;
        (*expires_at > now).then_some(*tokens)
    }

    fn retain(&self, key: &str, tokens: i64, expires_at: f64, now: f64) {
        let Ok(mut counts) = self.counts.lock() else {
            return;
        };
        counts.retain(|existing, (_, deadline)| *deadline > now && existing != key);
        if counts.len() >= MAX_COUNTS {
            drop(counts.shift_remove_index(0));
        }
        counts.insert(key.to_owned(), (tokens, expires_at));
    }
}
