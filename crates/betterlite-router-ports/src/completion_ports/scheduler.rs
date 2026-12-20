use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_router::request_scheduler::error::SchedulerError;
use betterlite_router::request_scheduler::flow::FlowItem;
use betterlite_router::request_scheduler::schedule::{ScheduleOutcome, ScheduledCall};
use betterlite_router::request_scheduler::service::RequestScheduler;
use betterlite_router::router_core::headers;
use betterlite_router::routing_timeouts::plan::{
    DeploymentTimeouts, RequestTimeouts, RouterTimeouts, TimeoutPlan,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::Schedulers;
use betterlite_sdk::router_completion::types::{AsyncAnswer, AsyncAttempt, RouterError};

use super::errors::{current, err, request_model};
use crate::router_source::RouterSource;

// B346's Router.schedule_acompletion over the server's request scheduler.
pub struct SchedulerConfig {
    pub scheduler: Option<Arc<RequestScheduler>>,
    pub timeouts: RouterTimeouts,
}

pub struct SchedulerAdapter {
    source: Arc<dyn RouterSource>,
    config: Arc<SchedulerConfig>,
}

struct ScheduledAttempt {
    attempt: Arc<dyn AsyncAttempt>,
    request: RequestMap,
    healthy: usize,
    pending: Mutex<Option<AsyncAnswer>>,
}

impl SchedulerAdapter {
    #[must_use]
    pub fn new(source: Arc<dyn RouterSource>, config: Arc<SchedulerConfig>) -> Self {
        Self { source, config }
    }
}

impl ScheduledAttempt {
    fn stash(&self, answer: AsyncAnswer) {
        let mut held = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        *held = Some(answer);
    }
}

#[async_trait]
impl ScheduledCall for ScheduledAttempt {
    fn healthy_deployments(&self) -> usize {
        self.healthy
    }

    async fn call(&self) -> Result<headers::Response, Box<ErrorClass>> {
        match self.attempt.call(self.request.clone()).await {
            Ok(AsyncAnswer::Response(body)) => {
                let json = *body;
                if let Json::Object(fields) = &json {
                    return Ok(headers::Response::Object(fields.clone()));
                }
                self.stash(AsyncAnswer::Response(Box::new(json)));
                Ok(headers::Response::Opaque)
            }
            Ok(AsyncAnswer::Stream(stream)) => {
                self.stash(AsyncAnswer::Stream(stream));
                Ok(headers::Response::Opaque)
            }
            Err(error) => Err(Box::new(error.class)),
        }
    }
}

fn schedule_error(error: SchedulerError) -> RouterError {
    match error {
        SchedulerError::Provider { error, .. } => RouterError::from(*error),
        other @ (SchedulerError::QueueFull { .. }
        | SchedulerError::InvalidRequestId { .. }
        | SchedulerError::Key { .. }
        | SchedulerError::NotAQueue { .. }
        | SchedulerError::EmptyQueue { .. }
        | SchedulerError::Contended { .. }
        | SchedulerError::TimedOut { .. }
        | SchedulerError::Cancelled { .. }
        | SchedulerError::Local { .. }) => RouterError::from(other.to_string()),
    }
}

impl SchedulerAdapter {
    fn answer(
        outcome: ScheduleOutcome,
        held: &Mutex<Option<AsyncAnswer>>,
    ) -> Result<AsyncAnswer, RouterError> {
        match outcome.response {
            headers::Response::Object(fields) | headers::Response::Attributed(fields) => {
                Ok(AsyncAnswer::Response(Box::new(Json::Object(fields))))
            }
            headers::Response::Absent | headers::Response::Stream | headers::Response::Opaque => {
                let mut pending = held.lock().unwrap_or_else(PoisonError::into_inner);
                pending
                    .take()
                    .ok_or_else(|| RouterError::from("the scheduled call returned no answer"))
            }
        }
    }
}

#[async_trait]
impl Schedulers for SchedulerAdapter {
    async fn schedule(
        &self,
        request: RequestMap,
        priority: i64,
        call: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        let router = current(self.source.as_ref())?;
        let scheduler = self
            .config
            .scheduler
            .as_ref()
            .ok_or_else(|| RouterError::from("the request scheduler is not configured"))?;
        let priority_u8 = u8::try_from(priority).map_err(|_| {
            RouterError::from(format!("the request priority {priority} is out of range"))
        })?;
        let request_id = scheduler.next_request_id().map_err(err)?;
        let model = request_model(&request)?;
        let healthy = router
            .catalog_snapshot()
            .name_index
            .get(&model)
            .map_or(0, Vec::len);
        let plan = TimeoutPlan::new(
            Instant::now(),
            &self.config.timeouts,
            &RequestTimeouts::default(),
            &DeploymentTimeouts::default(),
        )
        .map_err(err)?;
        let item = FlowItem {
            priority: priority_u8,
            request_id,
            model,
        };
        let scheduled = ScheduledAttempt {
            attempt: call,
            request,
            healthy,
            pending: Mutex::new(None),
        };
        let outcome = scheduler
            .schedule(&item, &scheduled, &plan)
            .await
            .map_err(schedule_error)?;
        Self::answer(outcome, &scheduled.pending)
    }
}
