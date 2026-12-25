#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_core::api::messages_stream_logging::seams::LoggingJob;
use betterlite_logging::passthrough_stream_lifecycle::ports::{StreamJobKind, StreamLoggingJob};
use betterlite_logging::worker::{Admission, Rejection};

use super::super::PassThroughRuntime;
use super::base;

// one job per worker, each counting itself once it ran
fn jobs(ran: &Arc<AtomicUsize>) -> (LoggingJob, StreamLoggingJob) {
    let messages_ran = Arc::clone(ran);
    let stream_ran = Arc::clone(ran);
    let messages = LoggingJob {
        future: Box::pin(async move {
            messages_ran.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }),
    };
    let stream = StreamLoggingJob {
        kind: StreamJobKind::Success,
        work: Box::pin(async move {
            stream_ran.fetch_add(1, Ordering::SeqCst);
        }),
    };
    (messages, stream)
}

#[tokio::test]
async fn runtime_stop_runs_the_job_queued_on_each_worker_before_it_returns() {
    let runtime = PassThroughRuntime::new(base());
    let ran = Arc::new(AtomicUsize::new(0));
    let (messages, stream) = jobs(&ran);
    assert_eq!(
        runtime.messages_worker.enqueue(messages),
        Admission::Accepted
    );
    assert_eq!(runtime.worker.enqueue(stream), Admission::Accepted);
    assert_eq!(ran.load(Ordering::SeqCst), 0, "no job ran before the stop");
    runtime.stop_workers().await;
    assert_eq!(ran.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn runtime_stop_rejects_a_job_offered_after_it() {
    let runtime = PassThroughRuntime::new(base());
    runtime.stop_workers().await;
    let ran = Arc::new(AtomicUsize::new(0));
    let (messages, stream) = jobs(&ran);
    assert_eq!(
        runtime.messages_worker.enqueue(messages),
        Admission::Rejected(Rejection::Closed)
    );
    assert_eq!(
        runtime.worker.enqueue(stream),
        Admission::Rejected(Rejection::Closed)
    );
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}
