use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_key_budgets::alerts::BudgetAlertSink;
use betterlite_auth::auth_key_budgets::spend::SpendReader;
use betterlite_auth::team_budget_admission::alerts::TeamAlertSink;
use betterlite_core::shadow_evidence::cost::PriceMap;
use betterlite_db::shadow_tables::rows::ShadowTables;
use betterlite_models::judge_primitives::provider_qualified::ProviderCache;
use betterlite_models::resolution::ResolutionContext;
use chrono::{DateTime, Utc};

use crate::judge_targets::resolution::JudgeResolution;
use crate::judge_targets::sdk::JudgeSdk;
use crate::shadow_calls::{JudgeDeps, PositionCoin, ShadowDeps, ShadowRouterProvider};
use crate::shadow_eval_job_loading::attempt::SpendCounter;
use crate::shadow_eval_logger::traits::{SamplingClock, ShadowEvaluation, ShadowEvaluationCall};
use crate::shadow_evaluation::ShadowSample;
use crate::shadow_evaluation::advisory_budget::{AdvisoryDeps, CachedTeams};
use crate::shadow_evaluation::arm::RouterCalls;
use crate::shadow_evaluation::pipeline::{
    FunnelRecorder, JobSpendReader, PipelineDeps, run_shadow_eval,
};

mod tests;

pub struct AdvisoryBudgets {
    pub spend: Arc<dyn SpendReader>,
    pub teams: Arc<dyn CachedTeams>,
    pub key_alerts: Option<Arc<dyn BudgetAlertSink>>,
    pub team_alerts: Option<Arc<dyn TeamAlertSink>>,
    pub throttle_pct: Option<f64>,
}

pub struct JudgeParts {
    pub provider: Arc<dyn ShadowRouterProvider>,
    pub prices: Arc<dyn PriceMap + Send + Sync>,
    pub coin: Arc<dyn PositionCoin>,
    pub sdk: Arc<dyn JudgeSdk>,
    pub cache: ProviderCache,
    pub resolution: JudgeResolution,
}

pub struct PipelineEvaluation<Database, Counter> {
    pub database: Option<Database>,
    pub counter: Counter,
    pub funnel: Arc<dyn FunnelRecorder>,
    pub job_spend: Arc<dyn JobSpendReader>,
    pub budgets: AdvisoryBudgets,
    pub judging: JudgeParts,
    pub clock: Arc<dyn SamplingClock>,
}

#[async_trait]
impl<Database, Counter> ShadowEvaluation for PipelineEvaluation<Database, Counter>
where
    Database: ShadowTables,
    Counter: SpendCounter,
{
    async fn evaluate(&self, call: ShadowEvaluationCall) {
        let sample = sample_of(&call);
        let advisory = advisory_of(&self.budgets, self.clock.now());
        let context = self.judging.resolution.context();
        let calls = router_calls(&self.judging, &context);
        let deps = PipelineDeps {
            database: self.database.as_ref(),
            counter: &self.counter,
            funnel: self.funnel.as_ref(),
            advisory: &advisory,
            spend: self.job_spend.as_ref(),
            calls: &calls,
        };
        run_shadow_eval(&call.job, &sample, &deps).await;
    }
}

fn sample_of(call: &ShadowEvaluationCall) -> ShadowSample<'_> {
    ShadowSample {
        request_id: &call.request_id,
        messages: &call.messages,
        real_text: &call.real_text,
        real_model: &call.real_model,
        real_cost: call.real_cost,
        real_classifier_cost: call.real_classifier_cost,
        real_cache_hit: call.real_cache_hit,
        control_tier: call.control_tier.as_deref(),
        shadow_params: &call.shadow_params,
        parent_metadata: &call.parent_metadata,
    }
}

fn advisory_of(budgets: &AdvisoryBudgets, now: DateTime<Utc>) -> AdvisoryDeps<'_> {
    AdvisoryDeps {
        spend: budgets.spend.as_ref(),
        teams: budgets.teams.as_ref(),
        key_alerts: budgets.key_alerts.as_deref(),
        team_alerts: budgets.team_alerts.as_deref(),
        throttle_pct: budgets.throttle_pct,
        now,
    }
}

fn router_calls<'deps>(
    judging: &'deps JudgeParts,
    context: &'deps ResolutionContext<'deps>,
) -> RouterCalls<'deps> {
    let provider: &'deps dyn ShadowRouterProvider = judging.provider.as_ref();
    let prices: &'deps (dyn PriceMap + Sync) = judging.prices.as_ref();
    RouterCalls {
        shadow: ShadowDeps { provider, prices },
        judge: JudgeDeps {
            provider,
            coin: judging.coin.as_ref(),
            sdk: judging.sdk.as_ref(),
            cache: &judging.cache,
            context,
            prices,
        },
    }
}
