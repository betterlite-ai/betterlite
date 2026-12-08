use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_db::shadow_tables::rows::FunnelStage;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use tokio_util::task::TaskTracker;

use super::admission::{AdmissionState, SlotRelease, lock};
use super::error::ShadowEvalError;
use super::hook;
use super::hook::Sample;
use super::traits::{
    ActiveJobSource, SamplingClock, ShadowEvaluation, ShadowEvaluationCall, ShadowRouterAliases,
};
use crate::shadow_eval_job_loading::jobs::ActiveShadowEvalJob;
use crate::shadow_evaluation::pipeline::FunnelRecorder;

// Concurrent shadow+judge pipelines per pod: a traffic spike turns into skipped samples rather than a task pileup
pub const MAX_CONCURRENT_SHADOW_TASKS: usize = 16;

// no `_PROXY_` in the name, so a no-log request never reaches the hook
pub const SHADOW_EVAL_CALLBACK_NAME: &str = "ShadowEvalLogger";

// Everything the hook reads, injected through one constructor and nothing global
pub struct ShadowEvalDeps {
    pub jobs: Arc<dyn ActiveJobSource>,
    pub funnel: Arc<dyn FunnelRecorder>,
    pub router: Arc<dyn ShadowRouterAliases>,
    pub evaluation: Arc<dyn ShadowEvaluation>,
    pub clock: Arc<dyn SamplingClock>,
    pub tasks: TaskTracker,
}

pub struct ShadowEvalLogger {
    pub(crate) jobs: Arc<dyn ActiveJobSource>,
    pub(crate) funnel: Arc<dyn FunnelRecorder>,
    pub(crate) router: Arc<dyn ShadowRouterAliases>,
    pub(crate) evaluation: Arc<dyn ShadowEvaluation>,
    pub(crate) clock: Arc<dyn SamplingClock>,
    pub(crate) tasks: TaskTracker,
    pub admission: Arc<Mutex<AdmissionState>>,
}

impl ShadowEvalLogger {
    pub fn new(deps: ShadowEvalDeps) -> Self {
        Self {
            jobs: deps.jobs,
            funnel: deps.funnel,
            router: deps.router,
            evaluation: deps.evaluation,
            clock: deps.clock,
            tasks: deps.tasks,
            admission: Arc::new(Mutex::new(AdmissionState::default())),
        }
    }

    async fn schedule(
        &self,
        event: &LoggerEvent,
        call: &SuccessCall,
    ) -> Result<(), ShadowEvalError> {
        let Some(gated) = hook::gated(event, call)? else {
            return Ok(());
        };
        let Some(sample) = hook::sample(self, event, call, &gated).await else {
            return Ok(());
        };
        self.start(sample);
        Ok(())
    }

    // step 8: the in-flight cap per job, the arm-counted starts, and one detached pipeline per admitted job
    fn start(&self, sample: Sample) {
        for job in sample.jobs {
            if !self.admit(&job) {
                self.funnel.record(&job.id, FunnelStage::Shed);
                continue;
            }
            let call = ShadowEvaluationCall {
                job,
                request_id: sample.request_id.clone(),
                messages: sample.messages.clone(),
                real_text: sample.real_text.clone(),
                real_model: sample.real_model.clone(),
                real_cost: sample.real_cost,
                real_classifier_cost: sample.real_classifier_cost,
                real_cache_hit: sample.real_cache_hit,
                control_tier: sample.control_tier.clone(),
                shadow_params: sample.shadow_params.clone(),
                parent_metadata: sample.parent_metadata.clone(),
            };
            let admission = Arc::clone(&self.admission);
            let evaluation = Arc::clone(&self.evaluation);
            self.tasks.spawn(async move {
                let _slot = SlotRelease { admission };
                evaluation.evaluate(call).await;
            });
        }
    }

    // one start writes one attempt row per arm, so admission counts every arm against max_turns
    fn admit(&self, job: &ActiveShadowEvalJob) -> bool {
        let mut state = lock(&self.admission);
        if state.in_flight >= MAX_CONCURRENT_SHADOW_TASKS {
            return false;
        }
        let arms = i64::try_from(job.arm_router_names.len()).unwrap_or(i64::MAX);
        let starts = state.job_starts.entry(job.id.clone()).or_insert(0);
        *starts = starts.saturating_add(arms);
        state.in_flight = state.in_flight.saturating_add(1);
        true
    }
}

#[async_trait]
impl CallbackLogger for ShadowEvalLogger {
    fn callback_name(&self) -> &str {
        SHADOW_EVAL_CALLBACK_NAME
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    // LiteLLM's blanket except: a failure logs at debug and the successful request is never failed for it
    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        if let Err(error) = self.schedule(&event, &call).await {
            tracing::debug!("shadow_eval: failed to schedule task: {error}");
        }
        Ok(())
    }
}
