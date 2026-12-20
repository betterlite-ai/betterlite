use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use betterlite_db::shadow_tables::rows::FunnelStage;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_server_inference::judge_targets::router::JudgeRouter;
use betterlite_server_inference::shadow_calls::{ShadowRouter, ShadowRouterProvider};
use betterlite_server_inference::shadow_eval_job_loading::cache::ActiveJobs;
use betterlite_server_inference::shadow_eval_job_loading::loader::LoadedJobs;
use betterlite_server_inference::shadow_eval_logger::traits::{
    ActiveJobSource, SamplingClock, ShadowEvaluation, ShadowEvaluationCall, ShadowRouterAliases,
};
use betterlite_server_inference::shadow_evaluation::pipeline::FunnelRecorder;
use chrono::{DateTime, Utc};
use tokio::runtime::{Builder, Runtime};

pub(crate) fn locked<Items>(log: &Mutex<Items>) -> MutexGuard<'_, Items> {
    match log.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

pub(crate) fn failure(class: &str, message: &str) -> Box<HelperError> {
    Box::new(HelperError {
        class: class.to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: message.to_owned(),
    })
}

pub(crate) fn build_runtime() -> Result<Runtime, Box<HelperError>> {
    Builder::new_current_thread()
        .build()
        .map_err(|error| failure("RuntimeError", &error.to_string()))
}

// the cache the Python adapter preloads, returned without a refill so the seeded starts survive
pub(crate) struct JobsFake {
    pub(crate) jobs: ActiveJobs,
}

#[async_trait]
impl ActiveJobSource for JobsFake {
    async fn read_jobs(&self, _now: DateTime<Utc>) -> LoadedJobs {
        LoadedJobs {
            jobs: self.jobs.clone(),
            refilled: false,
        }
    }
}

#[derive(Default)]
pub(crate) struct FunnelFake {
    pub(crate) events: Mutex<Vec<(String, FunnelStage)>>,
}

impl FunnelRecorder for FunnelFake {
    fn record(&self, job_id: &str, stage: FunnelStage) {
        locked(&self.events).push((job_id.to_owned(), stage));
    }
}

// an empty alias map is LiteLLM's None provider: every model group stays as written
pub(crate) struct RouterFake {
    pub(crate) aliases: BTreeMap<String, String>,
}

impl ShadowRouterProvider for RouterFake {
    fn shadow_router(&self) -> Option<Arc<dyn ShadowRouter>> {
        None
    }

    fn judge_router(&self) -> Option<Arc<dyn JudgeRouter>> {
        None
    }
}

impl ShadowRouterAliases for RouterFake {
    fn model_group_aliases(&self) -> BTreeMap<String, String> {
        self.aliases.clone()
    }
}

// the real pipeline replaced by a recorder, as the Python adapter replaces _run_shadow_eval
#[derive(Default)]
pub(crate) struct EvaluationFake {
    pub(crate) calls: Mutex<Vec<ShadowEvaluationCall>>,
}

#[async_trait]
impl ShadowEvaluation for EvaluationFake {
    async fn evaluate(&self, call: ShadowEvaluationCall) {
        locked(&self.calls).push(call);
    }
}

// the real clock, as LiteLLM's _sampled_jobs reads it: cases end their jobs in 2000 or 2999
pub(crate) struct SystemClock;

impl SamplingClock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}
