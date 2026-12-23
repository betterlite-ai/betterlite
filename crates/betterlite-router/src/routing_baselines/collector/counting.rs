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
use secrecy::SecretString;
use tokio::time::timeout;

use super::{BaselineRouter, COUNT_TIMEOUT, Clock, Collector, TokenCounter};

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

pub(super) async fn plan<C, R, T, S, M>(
    collector: &Collector<C, R, T, S, M>,
    target: &NativePredictionTarget,
    wire: &WireRequest<'_>,
    body: &str,
    usage: Option<&Usage>,
) -> (Option<CountedPromptCachePlan>, Option<String>)
where
    C: Clock,
    R: BaselineRouter,
    T: TokenCounter,
    S: ThinkingCacheSupport,
    M: MinimumCacheTokens,
{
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
    let counter = PlanCounter { collector, target };
    let outcome = timeout(
        COUNT_TIMEOUT,
        count_cache_plan(
            &target.model,
            &target.api_key,
            &cache_plan,
            &counter,
            &collector.thinking,
        ),
    )
    .await;
    match outcome {
        Ok(Ok(tokens)) => (Some(tokens), None),
        Ok(Err(reason)) => (None, Some(reason_name(reason))),
        Err(_elapsed) => (None, Some("token_count_timeout".to_owned())),
    }
}
