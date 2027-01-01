#![cfg(test)]

use std::collections::BTreeMap;
use std::future::pending;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_core::api::messages_stream_logging::seams::{LoggingJob, ReportedFailure};
use betterlite_logging::passthrough_stream_lifecycle::ports::{StreamJobKind, StreamLoggingJob};
use betterlite_logging::worker::{
    Admission, Callback, DEFAULT_MAX_QUEUE_SIZE, DEFAULT_TIMEOUT_SUMMARY_WINDOW, LoggingWorker,
    Rejection, WorkerSettings,
};
use futures_util::future::join;
use rstest::rstest;
use tokio::time::{sleep, timeout};
use tracing::Level;

use super::super::{PassThroughRuntime, RuntimeInputs};
use super::base;
use crate::api::anthropic_messages_routes::tests::support::auth_config;
use crate::app::pass_through::routes::deps::runtime::shared_runtime;
use crate::app::start;
use crate::health_readiness::tests::support::capture_logs;
use crate::routes::tests::{state_for, state_in};
use crate::server::ServerError;

fn stream_job(ran: &Arc<AtomicBool>) -> StreamLoggingJob {
    let flag = Arc::clone(ran);
    StreamLoggingJob {
        kind: StreamJobKind::Success,
        work: Box::pin(async move { flag.store(true, Ordering::SeqCst) }),
    }
}

fn messages_job(ran: &Arc<AtomicBool>) -> LoggingJob {
    let flag = Arc::clone(ran);
    LoggingJob {
        future: Box::pin(async move {
            flag.store(true, Ordering::SeqCst);
            Ok::<(), ReportedFailure>(())
        }),
    }
}

// a messages job that runs after stop_workers began still reaches the pass-through worker
#[tokio::test(start_paused = true)]
async fn runtime_stop_runs_the_queued_jobs_and_rejects_later_ones() {
    let runtime = PassThroughRuntime::new(base());
    let direct = Arc::new(AtomicBool::new(false));
    let handed_ran = Arc::new(AtomicBool::new(false));
    let handed = Arc::new(Mutex::new(None));
    let streams = Arc::clone(&runtime.worker);
    let flag = Arc::clone(&handed_ran);
    let seen = Arc::clone(&handed);
    let queued = runtime.messages_worker.enqueue(LoggingJob {
        future: Box::pin(async move {
            sleep(Duration::from_secs(1)).await;
            *seen.lock().unwrap() = Some(streams.enqueue(stream_job(&flag)));
            Ok::<(), ReportedFailure>(())
        }),
    });
    assert_eq!(queued, Admission::Accepted);
    assert_eq!(
        runtime.worker.enqueue(stream_job(&direct)),
        Admission::Accepted
    );
    let other_stop = async {
        runtime.stop_workers().await;
        assert!(handed_ran.load(Ordering::SeqCst));
    };
    let ((), ()) = join(runtime.stop_workers(), other_stop).await;
    assert!(direct.load(Ordering::SeqCst));
    assert_eq!(*handed.lock().unwrap(), Some(Admission::Accepted));
    assert!(handed_ran.load(Ordering::SeqCst));
    let late = Arc::new(AtomicBool::new(false));
    let closed = Admission::Rejected(Rejection::Closed);
    assert_eq!(runtime.messages_worker.enqueue(messages_job(&late)), closed);
    assert_eq!(runtime.worker.enqueue(stream_job(&late)), closed);
    assert!(!late.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn runtime_stop_reports_only_successes_during_the_drain() {
    let runtime = PassThroughRuntime::new(base());
    let ran = Arc::new(AtomicBool::new(false));
    assert_eq!(
        runtime.worker.enqueue(stream_job(&ran)),
        Admission::Accepted
    );
    runtime.worker.flush().await;
    let failed = LoggingJob {
        future: Box::pin(async {
            Err(ReportedFailure {
                kind: "CallbackError".to_owned(),
                message: "no result".to_owned(),
            })
        }),
    };
    assert_eq!(runtime.messages_worker.enqueue(failed), Admission::Accepted);
    let next = Arc::new(AtomicBool::new(false));
    assert_eq!(
        runtime.messages_worker.enqueue(messages_job(&next)),
        Admission::Accepted
    );
    assert_eq!(
        runtime.worker.enqueue(stream_job(&next)),
        Admission::Accepted
    );
    let (log, guard) = capture_logs(Level::DEBUG);
    runtime.stop_workers().await;
    let first = log.contents();
    assert!(first.contains("Flushing 3 remaining events"));
    assert!(first.contains("Successfully flushed 2 events"));
    assert!(!first.contains("Queue is empty"));
    assert_eq!(runtime.messages_worker.stats().failed, 1);
    assert!(next.load(Ordering::SeqCst));
    runtime.stop_workers().await;
    drop(guard);
    assert_eq!(log.contents(), first);
}

#[tokio::test(start_paused = true)]
async fn runtime_stop_reports_empty_queues_only_once() {
    let runtime = PassThroughRuntime::new(base());
    let (log, guard) = capture_logs(Level::DEBUG);
    runtime.stop_workers().await;
    runtime.stop_workers().await;
    drop(guard);
    let output = log.contents();
    assert_eq!(output.matches("Queue is empty").count(), 1);
    assert!(!output.contains("Successfully flushed"));
}

#[tokio::test(start_paused = true)]
async fn runtime_stop_after_tracker_timeout_reports_lost_jobs_once() {
    let server = state_for(&auth_config());
    let runtime = shared_runtime(&server).unwrap();
    let tracker = server.shared.audit.tasks.lock().unwrap().clone();
    let stalled = LoggingJob {
        future: Box::pin(pending()),
    };
    assert_eq!(
        runtime.messages_worker.enqueue(stalled),
        Admission::Accepted
    );
    sleep(Duration::from_millis(10)).await;
    assert_eq!(runtime.messages_worker.stats().started, 1);
    let (log, guard) = capture_logs(Level::INFO);
    tracker.close();
    timeout(Duration::from_secs(10), tracker.wait())
        .await
        .unwrap();
    let drained = log.contents();
    assert_eq!(drained.matches("Flushing 1 remaining events").count(), 1);
    assert_eq!(drained.matches("messages=1 streams=0").count(), 1);
    assert_eq!(drained.matches("Successfully flushed 0 events").count(), 1);
    runtime.stop_workers().await;
    drop(guard);
    assert_eq!(log.contents(), drained);
}

#[tokio::test(start_paused = true)]
async fn runtime_stop_on_background_close_drains_messages_before_streams() {
    let server = state_for(&auth_config());
    shared_runtime(&server).unwrap();
    let runtime = server.shared.pass_through_logging.get().unwrap();
    let tracker = server.shared.audit.tasks.lock().unwrap().clone();
    let ran = Arc::new(AtomicBool::new(false));
    let handoff = stream_job(&ran);
    let streams = Arc::clone(&runtime.worker);
    let queued = runtime.messages_worker.enqueue(LoggingJob {
        future: Box::pin(async move {
            sleep(Duration::from_secs(1)).await;
            assert_eq!(streams.enqueue(handoff), Admission::Accepted);
            Ok(())
        }),
    });
    assert_eq!(queued, Admission::Accepted);
    tracker.close();
    timeout(Duration::from_secs(10), tracker.wait())
        .await
        .unwrap();
    assert!(ran.load(Ordering::SeqCst));
    let closed = Admission::Rejected(Rejection::Closed);
    assert_eq!(runtime.messages_worker.enqueue(messages_job(&ran)), closed);
    assert_eq!(runtime.worker.enqueue(stream_job(&ran)), closed);
}

// LiteLLM's float(os.getenv("MAX_TIME_TO_CLEAR_QUEUE", 5.0)) raises at import, so the proxy never serves on a bad value
#[rstest]
#[case::unset(None, true)]
#[case::empty(Some(""), true)]
#[case::seconds(Some("2.5"), true)]
#[case::not_a_number(Some("soon"), false)]
#[tokio::test]
async fn runtime_stop_startup_validates_the_drain_timeout(
    #[case] value: Option<&str>,
    #[case] starts: bool,
) {
    let environment: BTreeMap<String, String> = value
        .map(|text| (String::from("MAX_TIME_TO_CLEAR_QUEUE"), String::from(text)))
        .into_iter()
        .collect();
    let server = state_in(&auth_config(), environment);
    let started = start(&server).await;
    assert_eq!(server.shared.pass_through_logging.get().is_some(), starts);
    match started {
        Ok(()) => assert!(starts),
        Err(error) => {
            assert!(!starts);
            assert!(matches!(error, ServerError::PassThroughRuntime(_)));
            assert!(
                error
                    .to_string()
                    .contains("MAX_TIME_TO_CLEAR_QUEUE is not a number")
            );
        }
    }
}

fn short_drain<Job>() -> Arc<LoggingWorker<Job>>
where
    Job: Callback,
{
    let settings = WorkerSettings {
        max_queue_size: DEFAULT_MAX_QUEUE_SIZE,
        concurrency: 1,
        event_timeout: Duration::from_secs(60),
        shutdown_drain: Duration::from_secs(1),
        timeout_summary_window: DEFAULT_TIMEOUT_SUMMARY_WINDOW,
    };
    Arc::new(LoggingWorker::start(settings).unwrap())
}

enum Stalled {
    Neither,
    Messages,
    Streams,
}

#[rstest]
#[case::both_drain(Stalled::Neither, None)]
#[case::messages_hang(Stalled::Messages, Some("messages=1 streams=0"))]
#[case::streams_hang(Stalled::Streams, Some("messages=0 streams=1"))]
#[tokio::test(start_paused = true)]
async fn runtime_stop_warns_when_a_queue_does_not_drain(
    #[case] stalled: Stalled,
    #[case] counts: Option<&str>,
) {
    let (log, guard) = capture_logs(Level::WARN);
    let runtime = PassThroughRuntime::new(RuntimeInputs {
        worker: short_drain(),
        messages_worker: short_drain(),
        ..base()
    });
    match stalled {
        Stalled::Neither => {}
        Stalled::Messages => {
            let hanging = LoggingJob {
                future: Box::pin(pending()),
            };
            assert_eq!(
                runtime.messages_worker.enqueue(hanging),
                Admission::Accepted
            );
        }
        Stalled::Streams => {
            let hanging = StreamLoggingJob {
                kind: StreamJobKind::Success,
                work: Box::pin(pending()),
            };
            assert_eq!(runtime.worker.enqueue(hanging), Admission::Accepted);
        }
    }
    sleep(Duration::from_millis(10)).await;
    runtime.stop_workers().await;
    drop(guard);
    let output = log.contents();
    assert_eq!(
        output.contains("stopped before their queues drained"),
        counts.is_some()
    );
    if let Some(fields) = counts {
        assert!(output.contains(fields), "{output}");
    }
}
