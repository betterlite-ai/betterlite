#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_auth::auth_key_budgets::alerts::{BudgetAlertKind, BudgetAlertSink};
use betterlite_auth::auth_key_budgets::spend::SpendReader;
use betterlite_auth::team_budget_admission::alerts::{TeamAlertKind, TeamAlertSink};
use betterlite_core::shadow_evidence::cost::PriceMap;
use betterlite_db::shadow_tables::rows::{AttemptOutcome, FunnelStage, ShadowAttemptRow};
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::judge_primitives::provider_qualified::ProviderCache;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use chrono::{DateTime, TimeZone as _, Utc};
use indexmap::IndexMap;
use rust_decimal::Decimal;

use super::{AdvisoryBudgets, JudgeParts, PipelineEvaluation};
use crate::judge_targets::resolution::JudgeResolution;
use crate::judge_targets::router::JudgeRouter;
use crate::judge_targets::sdk::JudgeSdk;
use crate::shadow_calls::judge_call::tests::{
    Coin, Prices, Provider, Recorder, RouterFake, SdkFake, ShadowRouterFake, erased, erased_shadow,
    verdict,
};
use crate::shadow_calls::{PositionCoin, ShadowRouter, ShadowRouterProvider};
use crate::shadow_eval_job_loading::jobs::{ActiveShadowEvalJob, ShadowEvalDirection};
use crate::shadow_eval_logger::traits::{
    SamplingClock, ShadowEvaluation as _, ShadowEvaluationCall,
};
use crate::shadow_evaluation::advisory_budget::CachedTeams;
use crate::shadow_evaluation::pipeline::{FunnelRecorder, JobSpendReader};
use crate::shadow_evaluation::tests::{
    Alerts, Attempts, FunnelLog, JobSpendFake, JobSpendRead, SpendAnswer, SpendFake, SpendLog,
    SpendRead, SpendScript, TeamAnswer, TeamsFake, add_field, decimal, eval_job, hook_metadata,
    json, key_auth, now, team_row,
};

struct CountingClock {
    now: DateTime<Utc>,
    reads: AtomicUsize,
}

impl CountingClock {
    const fn new(now: DateTime<Utc>) -> Self {
        Self {
            now,
            reads: AtomicUsize::new(0),
        }
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

impl SamplingClock for CountingClock {
    fn now(&self) -> DateTime<Utc> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.now
    }
}

struct Parts {
    attempts: Attempts,
    counter: SpendLog,
    funnel: FunnelLog,
    spend: SpendFake,
    teams: TeamsFake,
    alerts: Alerts,
    job_spend: JobSpendFake,
    recorder: Arc<Recorder>,
    shadow: Arc<ShadowRouterFake>,
    judge: Option<Arc<RouterFake>>,
    coin: Coin,
    prices: Prices,
    clock: Arc<CountingClock>,
    has_database: bool,
    throttle_pct: Option<f64>,
}

impl Parts {
    fn new() -> Self {
        Self {
            attempts: Attempts::new(),
            counter: SpendLog::new(),
            funnel: FunnelLog::new(),
            spend: SpendFake::new(
                SpendScript::Value(decimal("0")),
                SpendScript::Value(decimal("0")),
            ),
            teams: TeamsFake::new(TeamAnswer::NoDatabase),
            alerts: Alerts::default(),
            job_spend: JobSpendFake::new(SpendAnswer::Spend(Decimal::ZERO)),
            recorder: Arc::new(Recorder::new(Some(verdict("A", "0.9")))),
            shadow: Arc::new(
                ShadowRouterFake::reply(shadow_answer())
                    .writing(json(r#"{"tier_label":"premium"}"#)),
            ),
            judge: None,
            coin: Coin(false),
            prices: Prices(decimal("0.25")),
            clock: Arc::new(CountingClock::new(now())),
            has_database: true,
            throttle_pct: None,
        }
    }

    fn build(&self) -> PipelineEvaluation<Attempts, SpendLog> {
        let funnel: Arc<dyn FunnelRecorder> = Arc::new(self.funnel.clone());
        let job_spend: Arc<dyn JobSpendReader> = Arc::new(self.job_spend.clone());
        let clock: Arc<dyn SamplingClock> = Arc::<CountingClock>::clone(&self.clock);
        PipelineEvaluation {
            database: self.has_database.then(|| self.attempts.clone()),
            counter: self.counter.clone(),
            funnel,
            job_spend,
            budgets: self.budgets_of(),
            judging: self.judging_of(),
            clock,
        }
    }

    fn budgets_of(&self) -> AdvisoryBudgets {
        let spend: Arc<dyn SpendReader> = Arc::new(self.spend.clone());
        let teams: Arc<dyn CachedTeams> = Arc::new(self.teams.clone());
        let key_alerts: Option<Arc<dyn BudgetAlertSink>> = Some(Arc::new(self.alerts.clone()));
        let team_alerts: Option<Arc<dyn TeamAlertSink>> = Some(Arc::new(self.alerts.clone()));
        AdvisoryBudgets {
            spend,
            teams,
            key_alerts,
            team_alerts,
            throttle_pct: self.throttle_pct,
        }
    }

    fn judging_of(&self) -> JudgeParts {
        let provider: Arc<dyn ShadowRouterProvider> = Arc::new(self.provider());
        let prices: Arc<dyn PriceMap + Send + Sync> = Arc::new(Prices(self.prices.0));
        let coin: Arc<dyn PositionCoin> = Arc::new(Coin(self.coin.0));
        let sdk: Arc<dyn JudgeSdk> = Arc::new(SdkFake {
            recorder: Arc::clone(&self.recorder),
        });
        JudgeParts {
            provider,
            prices,
            coin,
            sdk,
            cache: ProviderCache::default(),
            resolution: bundled_resolution(),
        }
    }

    fn provider(&self) -> Provider {
        let shadow: Option<Arc<dyn ShadowRouter>> = Some(erased_shadow(&self.shadow));
        let judge: Option<Arc<dyn JudgeRouter>> = self.judge.as_ref().map(erased);
        Provider { shadow, judge }
    }
}

fn bundled_resolution() -> JudgeResolution {
    let mut bundled = BundledCatalog::default();
    let catalog = bundled.get();
    JudgeResolution {
        catalog,
        known_model_names: BTreeSet::new(),
        custom_providers: BTreeSet::new(),
        environment: BTreeMap::new(),
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    }
}

fn shadow_answer() -> Json {
    json(
        r#"{"model":"shadow-served","choices":[{"message":{"content":"shadow answer"},"finish_reason":"stop"}]}"#,
    )
}

fn sample_messages() -> Vec<Json> {
    vec![Json::Object(IndexMap::from([
        ("role".to_owned(), Json::Text("user".to_owned())),
        ("content".to_owned(), Json::Text("hi".to_owned())),
    ]))]
}

fn call_for(job: ActiveShadowEvalJob) -> ShadowEvaluationCall {
    ShadowEvaluationCall {
        job,
        request_id: "req-1".to_owned(),
        messages: sample_messages(),
        real_text: "real answer".to_owned(),
        real_model: "gpt-4o".to_owned(),
        real_cost: decimal("0.1"),
        real_classifier_cost: decimal("0.02"),
        real_cache_hit: true,
        control_tier: None,
        shadow_params: IndexMap::from([("temperature".to_owned(), json("0.2"))]),
        parent_metadata: IndexMap::new(),
    }
}

fn judge_job(id: &str, judge_model: &str) -> ActiveShadowEvalJob {
    let mut job = eval_job(id, &["router-a"], None);
    job.judge_model = judge_model.to_owned();
    job
}

fn assert_withheld(parts: &Parts, job_id: &str) {
    assert_eq!(
        parts.funnel.events(),
        vec![(job_id.to_owned(), FunnelStage::Withheld)]
    );
    assert!(parts.attempts.rows().is_empty());
    assert!(parts.counter.entries().is_empty());
    assert!(parts.shadow.calls().is_empty());
    assert!(parts.recorder.calls().is_empty());
}

fn assert_row_identity(row: &ShadowAttemptRow, arm: &str) {
    assert_eq!(row.job_id, "job-1");
    assert_eq!(row.request_id, "req-1");
    assert_eq!(row.router_name, arm);
    assert_eq!(row.outcome, AttemptOutcome::Shadow);
    assert_eq!(row.tier.as_deref(), Some("premium"));
    assert_eq!(row.real_model.as_deref(), Some("gpt-4o"));
    assert_eq!(row.shadow_model.as_deref(), Some("shadow-served"));
    assert_eq!(row.confidence, Some(decimal("0.9")));
    assert_eq!(row.error, None);
}

fn assert_row_costs(row: &ShadowAttemptRow) {
    assert_eq!(row.judge_cost, decimal("0.25"));
    assert_eq!(row.shadow_cost, decimal("0.25"));
    assert_eq!(row.shadow_classifier_cost, Decimal::ZERO);
    assert_eq!(row.real_cost, Some(decimal("0.1")));
    assert_eq!(row.real_classifier_cost, decimal("0.02"));
    assert!(row.real_cache_hit);
}

fn assert_shadow_requests(parts: &Parts, sent: &ShadowEvaluationCall) {
    let calls = parts.shadow.calls();
    let models: Vec<String> = calls
        .iter()
        .map(|shadow_call| shadow_call.model.clone())
        .collect();
    assert_eq!(models, vec!["router-a".to_owned(), "router-b".to_owned()]);
    for shadow_call in &calls {
        assert_eq!(shadow_call.messages, sent.messages);
        assert_eq!(shadow_call.params, sent.shadow_params);
        assert_eq!(
            shadow_call.metadata.get("user_api_key"),
            Some(&Json::Text("sk-shadowed".to_owned()))
        );
    }
}

fn assert_judge_calls(parts: &Parts, sent: &ShadowEvaluationCall) {
    let calls = parts.recorder.calls();
    assert_eq!(calls.len(), 2);
    for judge_call in &calls {
        assert_eq!(judge_call.model, "gpt-4o");
        assert_eq!(judge_call.messages.len(), 2);
        let Some(Json::Object(message)) = judge_call.messages.get(1) else {
            panic!("the judge call carries the user message");
        };
        let Some(Json::Text(prompt)) = message.get("content") else {
            panic!("the judge call carries the prompt text");
        };
        assert!(prompt.contains(sent.real_text.as_str()));
        assert!(prompt.contains("shadow answer"));
        let Some(Json::Object(metadata)) = judge_call.params.get("metadata") else {
            panic!("the judge call carries forwarded metadata");
        };
        assert_eq!(
            metadata.get("user_api_key"),
            Some(&Json::Text("sk-shadowed".to_owned()))
        );
        assert_eq!(
            metadata.get("internal_call_origin"),
            Some(&Json::Text("shadow_eval_judge".to_owned()))
        );
    }
}

fn assert_two_arm_rows(parts: &Parts, sent: &ShadowEvaluationCall) {
    let rows = parts.attempts.rows();
    assert_eq!(rows.len(), 2);
    for (index, arm) in ["router-a", "router-b"].iter().enumerate() {
        assert_row_identity(&rows[index], *arm);
        assert_row_costs(&rows[index]);
    }
    assert_shadow_requests(parts, sent);
    assert_judge_calls(parts, sent);
    assert!(parts.funnel.events().is_empty());
    assert!(parts.spend.reads().is_empty());
    assert!(parts.job_spend.reads().is_empty());
}

#[tokio::test]
async fn runner_two_arm_job_writes_a_row_per_arm_with_price_costs_and_unmasked_verdict() {
    let parts = Parts::new();
    let mut job = eval_job("job-1", &["router-a", "router-b"], None);
    job.judge_model = "gpt-4o".to_owned();
    let mut call = call_for(job);
    call.parent_metadata = IndexMap::from([(
        "user_api_key".to_owned(),
        Json::Text("sk-shadowed".to_owned()),
    )]);
    let sent = call.clone();
    let evaluation = parts.build();
    evaluation.evaluate(call).await;
    assert_two_arm_rows(&parts, &sent);
    assert_eq!(
        parts.counter.entries(),
        vec![
            ("spend:shadow_eval:job-1".to_owned(), decimal("0.5")),
            ("spend:shadow_eval:job-1".to_owned(), decimal("0.5")),
        ]
    );
    assert_eq!(evaluation.judging.cache.len(), 1);
}

#[tokio::test]
async fn runner_reverse_job_names_the_baseline_model_and_keeps_the_control_tier() {
    let parts = Parts::new();
    let mut job = judge_job("job-2", "gpt-4o");
    job.direction = ShadowEvalDirection::Reverse;
    job.baseline_model = Some("baseline-model".to_owned());
    let mut call = call_for(job);
    call.control_tier = Some("control".to_owned());
    let evaluation = parts.build();
    evaluation.evaluate(call).await;
    let calls = parts.shadow.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].model, "baseline-model");
    let rows = parts.attempts.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].job_id, "job-2");
    assert_eq!(rows[0].outcome, AttemptOutcome::Shadow);
    assert_eq!(rows[0].tier.as_deref(), Some("control"));
}

#[tokio::test]
async fn runner_over_budget_key_withholds_and_schedules_the_key_alert() {
    let mut parts = Parts::new();
    parts.spend = SpendFake::new(
        SpendScript::Value(decimal("1")),
        SpendScript::Value(decimal("0")),
    );
    let mut job = judge_job("job-1", "gpt-4o");
    job.max_budget = Some(decimal("5"));
    let mut call = call_for(job);
    call.parent_metadata = hook_metadata(key_auth(Some("1"), "1", None));
    let evaluation = parts.build();
    evaluation.evaluate(call).await;
    assert_withheld(&parts, "job-1");
    assert_eq!(
        parts.spend.reads(),
        vec![SpendRead {
            counter_key: "spend:key:token-1".to_owned(),
            fallback_spend: decimal("1"),
            max_budget: Some(decimal("1")),
        }]
    );
    let alerts = parts.alerts.budget_alerts();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].kind, BudgetAlertKind::TokenBudget);
    assert_eq!(alerts[0].spend, decimal("1"));
    assert!(parts.job_spend.reads().is_empty());
}

#[tokio::test]
async fn runner_over_budget_team_withholds_and_schedules_the_team_alert() {
    let mut parts = Parts::new();
    parts.spend = SpendFake::new(
        SpendScript::Value(decimal("1")),
        SpendScript::Value(decimal("5.01")),
    );
    parts.teams = TeamsFake::new(TeamAnswer::Found(Box::new(team_row("team-1", "5", "5"))));
    let mut call = call_for(judge_job("job-1", "gpt-4o"));
    call.parent_metadata = hook_metadata(key_auth(Some("10"), "1", Some("team-1")));
    let evaluation = parts.build();
    evaluation.evaluate(call).await;
    assert_withheld(&parts, "job-1");
    assert_eq!(parts.teams.lookups(), vec!["team-1".to_owned()]);
    let alerts = parts.alerts.team_alerts();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].kind, TeamAlertKind::TeamBudget);
}

#[tokio::test]
async fn runner_throttled_over_budget_key_runs_the_arms() {
    let mut parts = Parts::new();
    parts.spend = SpendFake::new(
        SpendScript::Value(decimal("1")),
        SpendScript::Value(decimal("0")),
    );
    parts.throttle_pct = Some(0.5_f64);
    let mut call = call_for(judge_job("job-1", "gpt-4o"));
    let mut auth = key_auth(Some("1"), "1", None);
    add_field(
        &mut auth,
        "metadata",
        json(r#"{"throttle_on_budget_exceeded":true}"#),
    );
    add_field(&mut auth, "tpm_limit", json("100"));
    call.parent_metadata = hook_metadata(auth);
    let evaluation = parts.build();
    evaluation.evaluate(call).await;
    assert!(parts.funnel.events().is_empty());
    assert_eq!(parts.shadow.calls().len(), 1);
    assert_eq!(parts.attempts.rows().len(), 1);
}

#[tokio::test]
async fn runner_job_counter_at_max_budget_withholds() {
    let mut parts = Parts::new();
    parts.job_spend = JobSpendFake::new(SpendAnswer::Spend(decimal("5")));
    let mut job = judge_job("job-1", "gpt-4o");
    job.max_budget = Some(decimal("5"));
    job.spend = decimal("2");
    let evaluation = parts.build();
    evaluation.evaluate(call_for(job)).await;
    assert_withheld(&parts, "job-1");
    assert_eq!(
        parts.job_spend.reads(),
        vec![JobSpendRead {
            counter_key: "spend:shadow_eval:job-1".to_owned(),
            fallback_spend: decimal("2"),
            max_budget: decimal("5"),
        }]
    );
}

#[tokio::test]
async fn runner_bundled_catalog_judge_model_reaches_the_sdk() {
    let parts = Parts::new();
    let evaluation = parts.build();
    evaluation
        .evaluate(call_for(judge_job("job-1", "gpt-4o")))
        .await;
    let calls = parts.recorder.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].model, "gpt-4o");
    assert_eq!(calls[0].fallbacks, None);
    let rows = parts.attempts.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].outcome, AttemptOutcome::Shadow);
    assert_eq!(rows[0].error, None);
    assert_eq!(rows[0].judge_cost, decimal("0.25"));
    assert_eq!(rows[0].shadow_model.as_deref(), Some("shadow-served"));
    assert_eq!(evaluation.judging.cache.len(), 1);
}

#[tokio::test]
async fn runner_unknown_judge_model_writes_a_judge_failure_row_without_the_sdk() {
    let parts = Parts::new();
    let evaluation = parts.build();
    evaluation
        .evaluate(call_for(judge_job("job-1", "no-such-judge-model")))
        .await;
    assert!(parts.recorder.calls().is_empty());
    let rows = parts.attempts.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].outcome, AttemptOutcome::Error);
    assert_eq!(
        rows[0].error.as_deref(),
        Some(
            "judge call failed: judge model no-such-judge-model resolves to no router deployment and no provider"
        )
    );
    assert_eq!(rows[0].shadow_model.as_deref(), Some("shadow-served"));
    assert_eq!(rows[0].shadow_cost, decimal("0.25"));
    assert_eq!(rows[0].judge_cost, Decimal::ZERO);
    assert_eq!(rows[0].confidence, None);
    assert_eq!(rows[0].real_model, None);
    assert_eq!(
        parts.counter.entries(),
        vec![("spend:shadow_eval:job-1".to_owned(), decimal("0.25"))]
    );
    assert_eq!(evaluation.judging.cache.len(), 1);
}

#[tokio::test]
async fn runner_router_served_judge_model_reaches_the_judge_router() {
    let mut parts = Parts::new();
    let router = Arc::new(RouterFake::new(
        vec!["gpt-4o".to_owned()],
        Arc::clone(&parts.recorder),
    ));
    parts.judge = Some(Arc::clone(&router));
    let evaluation = parts.build();
    evaluation
        .evaluate(call_for(judge_job("job-1", "gpt-4o")))
        .await;
    assert_eq!(router.teams(), vec![None]);
    let calls = parts.recorder.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].model, "gpt-4o");
    assert_eq!(calls[0].fallbacks, Some(Vec::new()));
    let rows = parts.attempts.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].outcome, AttemptOutcome::Shadow);
}

#[tokio::test]
async fn runner_evaluate_calls_share_one_provider_cache() {
    let parts = Parts::new();
    let evaluation = parts.build();
    evaluation
        .evaluate(call_for(judge_job("job-1", "gpt-4o")))
        .await;
    assert_eq!(evaluation.judging.cache.len(), 1);
    evaluation
        .evaluate(call_for(judge_job("job-1", "gpt-4o-mini")))
        .await;
    assert_eq!(evaluation.judging.cache.len(), 2);
    evaluation
        .evaluate(call_for(judge_job("job-1", "gpt-4o")))
        .await;
    assert_eq!(evaluation.judging.cache.len(), 2);
    let models: Vec<String> = parts
        .recorder
        .calls()
        .iter()
        .map(|call| call.model.clone())
        .collect();
    assert_eq!(
        models,
        vec![
            "gpt-4o".to_owned(),
            "gpt-4o-mini".to_owned(),
            "gpt-4o".to_owned()
        ]
    );
    assert_eq!(parts.attempts.rows().len(), 3);
}

#[tokio::test]
async fn runner_clock_is_read_once_per_call_and_drives_the_budget_time() {
    let mut parts = Parts::new();
    parts.spend = SpendFake::new(
        SpendScript::Value(decimal("12")),
        SpendScript::Value(decimal("0")),
    );
    parts.clock = Arc::new(CountingClock::new(
        Utc.with_ymd_and_hms(2999, 1, 1, 0, 0, 0).unwrap(),
    ));
    let mut call = call_for(judge_job("job-1", "gpt-4o"));
    let mut auth = key_auth(Some("10"), "12", None);
    add_field(
        &mut auth,
        "metadata",
        json(r#"{"temp_budget_increase":5,"temp_budget_expiry":"2099-01-01T00:00:00Z"}"#),
    );
    call.parent_metadata = hook_metadata(auth);
    let evaluation = parts.build();
    evaluation.evaluate(call.clone()).await;
    assert_eq!(parts.clock.reads(), 1);
    assert_eq!(
        parts.spend.reads(),
        vec![SpendRead {
            counter_key: "spend:key:token-1".to_owned(),
            fallback_spend: decimal("12"),
            max_budget: Some(decimal("10")),
        }]
    );
    assert_eq!(
        parts.funnel.events(),
        vec![("job-1".to_owned(), FunnelStage::Withheld)]
    );
    evaluation.evaluate(call).await;
    assert_eq!(parts.clock.reads(), 2);
    assert_eq!(parts.funnel.events().len(), 2);
    assert!(parts.shadow.calls().is_empty());
}

#[tokio::test]
async fn runner_coin_true_unmasks_the_verdict_as_real() {
    let mut parts = Parts::new();
    parts.coin = Coin(true);
    let evaluation = parts.build();
    evaluation
        .evaluate(call_for(judge_job("job-1", "gpt-4o")))
        .await;
    let rows = parts.attempts.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].outcome, AttemptOutcome::Real);
    assert_eq!(rows[0].confidence, Some(decimal("0.9")));
}

#[tokio::test]
async fn runner_pod_without_a_database_withholds_without_reading_budgets() {
    let mut parts = Parts::new();
    parts.has_database = false;
    let mut call = call_for(judge_job("job-1", "gpt-4o"));
    call.parent_metadata = hook_metadata(key_auth(Some("1"), "1", None));
    let evaluation = parts.build();
    evaluation.evaluate(call).await;
    assert_withheld(&parts, "job-1");
    assert!(parts.spend.reads().is_empty());
    assert!(parts.job_spend.reads().is_empty());
}
