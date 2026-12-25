use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::request_scheduler::flow::FlowItem;
use betterlite_router::request_scheduler::schedule::{ScheduleOutcome, ScheduledCall};
use betterlite_router::request_scheduler::service::RequestScheduler;
use betterlite_router::router_core::headers;
use betterlite_router::routing_timeouts::plan::{
    DeploymentTimeouts, RequestTimeouts, RouterTimeouts, TimeoutPlan,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::Schedulers;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, RouterError, RouterStream,
};

use super::error_classes::{scheduler_error, timeout_error};
use super::errors::request_model;
use crate::router_source::RouterSource;

const ADDITIONAL_HEADERS: &str = "additional_headers";

// B346's Router.schedule_acompletion over the server's request scheduler.
pub struct SchedulerConfig {
    pub scheduler: Option<Arc<RequestScheduler>>,
    pub timeouts: RouterTimeouts,
}

pub struct SchedulerAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<SchedulerConfig>,
}

struct ScheduledAttempt {
    attempt: Arc<dyn AsyncAttempt>,
    request: RequestMap,
    healthy: usize,
    pending: Mutex<Option<AsyncAnswer>>,
}

#[async_trait]
impl ScheduledCall for ScheduledAttempt {
    fn healthy_deployments(&self) -> usize {
        self.healthy
    }

    async fn call(&self) -> Result<headers::Response, Box<ErrorClass>> {
        let answer = match self.attempt.call(self.request.clone()).await {
            Ok(AsyncAnswer::Response(body)) => {
                if let Json::Object(fields) = body.as_ref() {
                    return Ok(headers::Response::Object(fields.clone()));
                }
                AsyncAnswer::Response(body)
            }
            Ok(AsyncAnswer::Stream(stream)) => {
                // the stream's hidden params are an attribute the scheduler stamps, as on HiddenParamsAsyncIteratorWrapper
                let hidden = stream.hidden_params();
                let mut held = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
                *held = Some(AsyncAnswer::Stream(stream));
                return Ok(headers::Response::Attributed(hidden));
            }
            Err(error) => return Err(Box::new(error.class)),
        };
        let mut held = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        *held = Some(answer);
        Ok(headers::Response::Opaque)
    }
}

// A scheduled stream whose additional headers carry what the scheduler stamped after the call.
struct StampedStream {
    inner: Box<dyn RouterStream>,
    stamped: JsonObject,
}

#[async_trait]
impl RouterStream for StampedStream {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        self.inner.next_chunk().await
    }

    async fn close(&mut self) {
        self.inner.close().await;
    }

    fn hidden_params(&self) -> JsonObject {
        let mut hidden = self.inner.hidden_params();
        let Some(Json::Object(headers)) = self.stamped.get(ADDITIONAL_HEADERS) else {
            return hidden;
        };
        if let Some(Json::Object(existing)) = hidden.get_mut(ADDITIONAL_HEADERS) {
            existing.extend(headers.clone());
        } else {
            let added = Json::Object(headers.clone());
            hidden.insert(String::from(ADDITIONAL_HEADERS), added);
        }
        hidden
    }
}

impl SchedulerAdapter {
    fn answer(
        outcome: ScheduleOutcome,
        held: &Mutex<Option<AsyncAnswer>>,
    ) -> Result<AsyncAnswer, RouterError> {
        let hidden = match outcome.response {
            headers::Response::Object(fields) => {
                return Ok(AsyncAnswer::Response(Box::new(Json::Object(fields))));
            }
            headers::Response::Attributed(fields) => Some(fields),
            headers::Response::Absent | headers::Response::Stream | headers::Response::Opaque => {
                None
            }
        };
        let answer = held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or_else(|| RouterError::from("the scheduled call returned no answer"))?;
        let Some(stamped) = hidden else {
            return Ok(answer);
        };
        match answer {
            AsyncAnswer::Stream(inner) => {
                let stream = StampedStream { inner, stamped };
                Ok(AsyncAnswer::Stream(Box::new(stream)))
            }
            AsyncAnswer::Response(body) => Ok(AsyncAnswer::Response(body)),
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
        let router = self.source.current()?;
        let Some(scheduler) = &self.config.scheduler else {
            return Err(RouterError::from("the request scheduler is not configured"));
        };
        let priority_u8 = u8::try_from(priority).map_err(|error| {
            RouterError::from(format!(
                "the request priority {priority} is out of range: {error}"
            ))
        })?;
        let request_id = scheduler.next_request_id().map_err(scheduler_error)?;
        let model = request_model(&request)?;
        let snapshot = router.catalog_snapshot();
        let healthy = snapshot.name_index.get(&model).map_or(0, Vec::len);
        let applied = router.applied_settings();
        let plan = TimeoutPlan::new(
            Instant::now(),
            &applied.router_timeouts(self.config.timeouts),
            &RequestTimeouts::default(),
            &DeploymentTimeouts::default(),
        )
        .map_err(|error| timeout_error(error.to_string(), error.status_code(), Some(&model), ""))?;
        let item = FlowItem {
            priority: priority_u8,
            request_id,
            model,
        };
        let queued = ScheduledAttempt {
            attempt: call,
            request,
            healthy,
            pending: Mutex::new(None),
        };
        let outcome = scheduler
            .schedule(&item, &queued, &plan)
            .await
            .map_err(scheduler_error)?;
        Self::answer(outcome, &queued.pending)
    }
}
