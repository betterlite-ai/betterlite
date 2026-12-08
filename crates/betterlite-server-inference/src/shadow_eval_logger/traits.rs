use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::shadow_tables::rows::ShadowTables;
use betterlite_models::decisions::Json;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use rust_decimal::Decimal;

use crate::shadow_calls::ShadowRouterProvider;
use crate::shadow_eval_job_loading::jobs::ActiveShadowEvalJob;
use crate::shadow_eval_job_loading::loader::{LoadedJobs, ShadowJobLoader};

// B4083's loader as the hook sees it: the jobs grouped by target, and whether this read refilled the cache
#[async_trait]
pub trait ActiveJobSource: Send + Sync {
    async fn read_jobs(&self, now: DateTime<Utc>) -> LoadedJobs;
}

#[async_trait]
impl<Database, Counter> ActiveJobSource for ShadowJobLoader<Database, Counter>
where
    Database: ShadowTables,
    Counter: Send + Sync,
{
    async fn read_jobs(&self, now: DateTime<Utc>) -> LoadedJobs {
        self.active_jobs(now).await
    }
}

// B4084's provider, plus the alias map its router resolves a model group through. A pod with no router
// answers an empty map, and B4083's canonical_group then leaves every name as it is.
pub trait ShadowRouterAliases: ShadowRouterProvider {
    fn model_group_aliases(&self) -> BTreeMap<String, String>;
}

// One sampled request's values, exactly what LiteLLM's _run_shadow_eval receives. The production impl
// turns them into B4085's ShadowSample and calls its pipeline.
#[derive(Clone)]
pub struct ShadowEvaluationCall {
    pub job: ActiveShadowEvalJob,
    pub request_id: String,
    pub messages: Vec<Json>,
    pub real_text: String,
    pub real_model: String,
    pub real_cost: Decimal,
    pub real_classifier_cost: Decimal,
    pub real_cache_hit: bool,
    pub control_tier: Option<String>,
    pub shadow_params: IndexMap<String, Json>,
    pub parent_metadata: IndexMap<String, Json>,
}

#[async_trait]
pub trait ShadowEvaluation: Send + Sync {
    async fn evaluate(&self, call: ShadowEvaluationCall);
}

pub trait SamplingClock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

// the production clock; tests inject a fixed one and the oracle helper the unix epoch
pub struct WallClock;

impl SamplingClock for WallClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}
