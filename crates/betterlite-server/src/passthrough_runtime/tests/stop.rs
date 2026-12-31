#![cfg(test)]

use std::fs::read_to_string;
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
use rstest::rstest;
use tempfile::NamedTempFile;
use tokio::time::sleep;
use tracing::subscriber::set_default;

use super::super::{PassThroughRuntime, RuntimeInputs};
use super::base;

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
    runtime.stop_workers().await;
    assert!(direct.load(Ordering::SeqCst));
    assert_eq!(*handed.lock().unwrap(), Some(Admission::Accepted));
    assert!(handed_ran.load(Ordering::SeqCst));
    let late = Arc::new(AtomicBool::new(false));
    let closed = Admission::Rejected(Rejection::Closed);
    assert_eq!(runtime.messages_worker.enqueue(messages_job(&late)), closed);
    assert_eq!(runtime.worker.enqueue(stream_job(&late)), closed);
    assert!(!late.load(Ordering::SeqCst));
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

#[rstest]
#[case::both_drain(false, false, false)]
#[case::messages_hang(true, false, true)]
#[case::streams_hang(false, true, true)]
#[tokio::test(start_paused = true)]
async fn runtime_stop_warns_when_a_queue_does_not_drain(
    #[case] messages_hang: bool,
    #[case] streams_hang: bool,
    #[case] warned: bool,
) {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let guard = set_default(subscriber);
    let runtime = PassThroughRuntime::new(RuntimeInputs {
        worker: short_drain(),
        messages_worker: short_drain(),
        ..base()
    });
    if messages_hang {
        let hanging = LoggingJob {
            future: Box::pin(async {
                pending::<()>().await;
                Ok::<(), ReportedFailure>(())
            }),
        };
        assert_eq!(
            runtime.messages_worker.enqueue(hanging),
            Admission::Accepted
        );
    }
    if streams_hang {
        let hanging = StreamLoggingJob {
            kind: StreamJobKind::Success,
            work: Box::pin(pending()),
        };
        assert_eq!(runtime.worker.enqueue(hanging), Admission::Accepted);
    }
    sleep(Duration::from_millis(10)).await;
    runtime.stop_workers().await;
    drop(guard);
    let written = read_to_string(log.path()).unwrap();
    assert_eq!(
        written.contains("stopped before their queues drained"),
        warned
    );
}
