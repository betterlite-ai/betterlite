use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;

use async_trait::async_trait;
use betterlite_router::jev_classifier::logging::{JevLogError, JevLogRecord, JevResponseObserver};
use betterlite_router::jev_classifier::service::JevClassifierService;
use betterlite_router::jev_classifier::transport::{
    JevCall, JevReply, JevTransport, JevTransportError,
};
use betterlite_router::jev_classifier::verdict::JevClassification;
use betterlite_router::llm_classifier::error::ClassifierError;
use betterlite_router::llm_classifier::service::ClassifierRequest;
use tokio::sync::Notify;

use super::output::{CallOut, Fields, LogOut, Outcome, call_out, log_out, outcome_of};
use super::service::{decisions_reply, http_reply, invalid, service};
use super::{Payload, Reply, Step};
use crate::router_probes::error::OperationError;

type Detached<'future> =
    Pin<Box<dyn Future<Output = Result<JevClassification, ClassifierError>> + Send + 'future>>;

pub(super) async fn drive(payload: &Payload) -> Result<Fields, OperationError> {
    let shared = Arc::new(Shared::new(payload.replies.clone()));
    let logs = Arc::new(Logs::default());
    let clock = Arc::new(AtomicU64::new(0));
    let observer: Arc<dyn JevResponseObserver> = Arc::clone(&logs);
    let classifier = service(payload, observer, Arc::clone(&clock))?;
    let steps = if payload.steps.is_empty() {
        vec![Step::default()]
    } else {
        payload.steps.clone()
    };
    let request = ClassifierRequest {
        prompt: &payload.prompt,
        system_prompt: None,
        request_kwargs: payload.request_kwargs.as_ref(),
        messages: &[],
        markers: &[],
        encrypted_task: None,
    };
    let outcomes = run_steps(&classifier, &request, &shared, &clock, &steps).await?;
    shared.release.notify_waiters();
    Ok(Fields {
        outcomes,
        calls: shared.calls(),
        logs: logs.records(),
    })
}

async fn run_steps(
    classifier: &JevClassifierService,
    request: &ClassifierRequest<'_>,
    shared: &Arc<Shared>,
    clock: &AtomicU64,
    steps: &[Step],
) -> Result<Vec<Outcome>, OperationError> {
    let mut outcomes = Vec::with_capacity(steps.len());
    for step in steps {
        clock.fetch_add(step.advance_ms, Ordering::SeqCst);
        outcomes.push(run_step(classifier, request, shared, step).await?);
    }
    Ok(outcomes)
}

// one call per step; a cancel step drops the future at its first await, as asyncio cancels a task
async fn run_step(
    classifier: &JevClassifierService,
    request: &ClassifierRequest<'_>,
    shared: &Arc<Shared>,
    step: &Step,
) -> Result<Outcome, OperationError> {
    let mut transport = Scripted {
        shared: Arc::clone(shared),
    };
    let mut call: Detached<'_> =
        Box::pin(async move { classifier.classify(request, &mut transport).await });
    if step.cancel {
        let polled = poll_fn(|context| match call.as_mut().poll(context) {
            Poll::Ready(result) => Poll::Ready(Some(result)),
            Poll::Pending => Poll::Ready(None),
        })
        .await;
        return match polled {
            Some(result) => recorded(result),
            None => Ok(Outcome::cancelled()),
        };
    }
    recorded(call.await)
}

fn recorded(result: Result<JevClassification, ClassifierError>) -> Result<Outcome, OperationError> {
    match result {
        Ok(classification) => Ok(outcome_of(&classification)),
        Err(error) => Err(invalid(&error)),
    }
}

struct Shared {
    replies: Mutex<VecDeque<Reply>>,
    calls: Mutex<Vec<CallOut>>,
    release: Notify,
}

impl Shared {
    fn new(replies: Vec<Reply>) -> Self {
        Self {
            replies: Mutex::new(VecDeque::from(replies)),
            calls: Mutex::new(Vec::new()),
            release: Notify::new(),
        }
    }

    fn record(&self, call: CallOut) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }

    fn calls(&self) -> Vec<CallOut> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

// the scripted transport: records the call, then serves the next reply or fails the way it says
struct Scripted {
    shared: Arc<Shared>,
}

#[async_trait]
impl JevTransport for Scripted {
    async fn call(&mut self, call: JevCall<'_>) -> Result<JevReply, JevTransportError> {
        self.shared.record(call_out(call));
        let reply = self
            .shared
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or_default();
        if reply.hang {
            self.shared.release.notified().await;
        }
        if reply.timeout {
            return Err(JevTransportError::Timeout);
        }
        match call {
            JevCall::Http(request) => Ok(JevReply::Http(Box::new(http_reply(&reply, request)))),
            JevCall::Decisions(_dispatch) => {
                Ok(JevReply::Decisions(Box::new(decisions_reply(&reply)?)))
            }
        }
    }
}

#[derive(Default)]
struct Logs {
    records: Mutex<Vec<JevLogRecord>>,
}

impl Logs {
    fn records(&self) -> Vec<LogOut> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(log_out)
            .collect()
    }
}

impl JevResponseObserver for Logs {
    fn observe(&self, record: &JevLogRecord) -> Result<(), JevLogError> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record.clone());
        Ok(())
    }
}
