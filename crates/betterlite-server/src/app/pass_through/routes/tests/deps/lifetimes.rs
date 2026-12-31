use std::convert::Infallible;
use std::fs::read_to_string;
use std::future::{pending, poll_fn};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Extensions, Request, Response};
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_logging::passthrough_stream_lifecycle::ports::{
    StreamJobKind, StreamLoggingJob, StreamLoggingQueue as _,
};
use betterlite_logging::worker::{
    Admission, DEFAULT_MAX_QUEUE_SIZE, DEFAULT_TIMEOUT_SUMMARY_WINDOW, LoggingWorker, Rejection,
    WorkerSettings,
};
use betterlite_server_base::middleware::budget_release::BudgetReleaseLayer;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use http_body::Body as _;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use tempfile::NamedTempFile;
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;
use tower::{Layer as _, ServiceExt as _, service_fn};
use tracing::subscriber::set_default;

use super::{Releases, reserve, server_state};
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::app::pass_through::routes::deps::runtime::{
    shared_runtime, stop_on_close, worker_settings,
};
use crate::budget_services::BudgetReleaser;
use crate::passthrough_runtime::tests::base;
use crate::passthrough_runtime::{PassThroughRuntime, RuntimeInputs};

fn job(ran: &Arc<AtomicBool>) -> StreamLoggingJob {
    let flag = Arc::clone(ran);
    StreamLoggingJob {
        kind: StreamJobKind::Success,
        work: Box::pin(async move { flag.store(true, Ordering::SeqCst) }),
    }
}

fn bound(handle: &ReservationHandle) -> bool {
    let held = handle.0.lock().unwrap();
    held.callback_bound
}

fn unbind(handle: &ReservationHandle) {
    handle.0.lock().unwrap().callback_bound = false;
}

// Background::drain waits for this tracker with no cap before the outbound drain and pipeline.stop
#[tokio::test]
async fn the_runtime_worker_drains_when_the_background_tracker_closes() {
    let state = server_state();
    let runtime = shared_runtime(&state).unwrap();
    let ran = Arc::new(AtomicBool::new(false));
    let queue = &runtime.streaming.queue;
    assert!(matches!(queue.submit(job(&ran)), Admission::Accepted));
    state.shared.shutdown.start_shutdown();
    let tracker = state.shared.audit.tasks.lock().unwrap().clone();
    tracker.close();
    timeout(Duration::from_secs(5), tracker.wait())
        .await
        .unwrap();
    assert!(ran.load(Ordering::SeqCst));
    assert!(!state.shared.http.tracker.is_closed());
    let late = queue.submit(job(&Arc::new(AtomicBool::new(false))));
    assert!(matches!(late, Admission::Rejected(Rejection::Closed)));
}

// a kept worker waits for the close, a losing build's stops at once, and one whose server is gone stops then
#[tokio::test(start_paused = true)]
async fn a_kept_worker_waits_for_the_close_or_the_end_of_its_server() {
    let tracker = TaskTracker::new();
    let runtime = || Arc::new(PassThroughRuntime::new(base()));
    let (kept, lost, orphan) = (runtime(), runtime(), runtime());
    let (owner, leaving) = (Arc::new(()), Arc::new(()));
    stop_on_close(&tracker, Arc::clone(&kept), Arc::downgrade(&owner));
    stop_on_close(&tracker, Arc::clone(&lost), Weak::<()>::new());
    stop_on_close(&tracker, Arc::clone(&orphan), Arc::downgrade(&leaving));
    sleep(Duration::from_secs(1)).await;
    let ran = Arc::new(AtomicBool::new(false));
    assert!(matches!(kept.worker.submit(job(&ran)), Admission::Accepted));
    assert!(matches!(
        orphan.worker.submit(job(&ran)),
        Admission::Accepted
    ));
    let refused = lost.worker.submit(job(&ran));
    assert!(matches!(refused, Admission::Rejected(Rejection::Closed)));
    drop(leaving);
    sleep(Duration::from_secs(1)).await;
    let ended = orphan.worker.submit(job(&ran));
    assert!(matches!(ended, Admission::Rejected(Rejection::Closed)));
    assert!(matches!(kept.worker.submit(job(&ran)), Admission::Accepted));
    tracker.close();
    timeout(Duration::from_secs(5), tracker.wait())
        .await
        .unwrap();
    let closed = kept.worker.submit(job(&ran));
    assert!(matches!(closed, Admission::Rejected(Rejection::Closed)));
}

fn hanging(_ran: &Arc<AtomicBool>) -> StreamLoggingJob {
    StreamLoggingJob {
        kind: StreamJobKind::Success,
        work: Box::pin(pending()),
    }
}

fn six_seconds(ran: &Arc<AtomicBool>) -> StreamLoggingJob {
    let mut delayed = job(ran);
    let callback = delayed.work;
    delayed.work = Box::pin(async move {
        sleep(Duration::from_secs(6)).await;
        callback.await;
    });
    delayed
}

// a 10 s MAX_TIME_TO_CLEAR_QUEUE window finishes a 6 s callback and cuts off one that never ends
#[rstest]
#[case::drained(job, false)]
#[case::slow(six_seconds, false)]
#[case::cut_off(hanging, true)]
#[tokio::test(start_paused = true)]
async fn a_worker_stopped_before_its_queue_drains_warns(
    #[case] work: fn(&Arc<AtomicBool>) -> StreamLoggingJob,
    #[case] warned: bool,
) {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let guard = set_default(subscriber);
    let settings = WorkerSettings {
        max_queue_size: DEFAULT_MAX_QUEUE_SIZE,
        concurrency: 1,
        event_timeout: Duration::from_secs(30),
        shutdown_drain: Duration::from_secs(10),
        timeout_summary_window: DEFAULT_TIMEOUT_SUMMARY_WINDOW,
    };
    let stopping = Arc::new(PassThroughRuntime::new(RuntimeInputs {
        worker: Arc::new(LoggingWorker::start(settings).unwrap()),
        ..base()
    }));
    let ran = Arc::new(AtomicBool::new(false));
    assert_eq!(stopping.worker.submit(work(&ran)), Admission::Accepted);
    sleep(Duration::from_millis(10)).await;
    let tracker = TaskTracker::new();
    stop_on_close(&tracker, stopping, Weak::<()>::new());
    tracker.close();
    timeout(Duration::from_secs(20), tracker.wait())
        .await
        .unwrap();
    drop(guard);
    let written = read_to_string(log.path()).unwrap();
    assert_eq!(
        written.contains("stopped before their queues drained"),
        warned
    );
    assert_eq!(ran.load(Ordering::SeqCst), !warned);
}

#[rstest]
#[case::unset(None, Some(Duration::from_secs(5)))]
#[case::empty(Some(""), Some(Duration::from_secs(5)))]
#[case::seconds(Some(" 2.5 "), Some(Duration::from_millis(2500)))]
#[case::negative(Some("-1"), Some(Duration::ZERO))]
#[case::unbounded(Some("inf"), Some(Duration::MAX))]
#[case::not_a_number(Some("soon"), None)]
fn drain_follows_clear_queue(#[case] text: Option<&str>, #[case] drain: Option<Duration>) {
    let set = text.map(|value| ("MAX_TIME_TO_CLEAR_QUEUE".to_owned(), value.to_owned()));
    let environment = set.into_iter().collect();
    let built = worker_settings(WorkerSettings::default(), &environment);
    assert_eq!(built.ok().map(|settings| settings.shutdown_drain), drain);
}

#[tokio::test]
async fn bound_routes_take_the_reservation_key_auth_stamped() {
    let state = server_state();
    let built = PassThroughState::new(&state).unwrap();
    let handle = ReservationHandle::new(Decimal::ONE, Vec::new(), Decimal::ZERO);
    let slot = ReservationSlot(Arc::new(Mutex::new(Some(handle.clone()))));
    let mut extensions = Extensions::new();
    extensions.insert(slot.clone());
    let (routes, held) = built.routes.bound(&extensions).unwrap();
    assert!(slot.0.lock().unwrap().is_none());
    let mut params = IndexMap::new();
    routes.handler.deps.binder.bind(&mut params);
    assert!(bound(&handle));
    unbind(&handle);
    routes.handler.deps.streaming.binder.bind(&mut params);
    assert!(bound(&handle));
    unbind(&handle);
    drop(held);
    let (empty, nothing) = built.routes.bound(&Extensions::new()).unwrap();
    empty.handler.deps.binder.bind(&mut params);
    assert!(!bound(&handle));
    assert!(nothing.handle.is_none());
}

// the release layer finds the slot empty, so only the dropped body releases it, and its exact size stays for gzip
#[tokio::test]
async fn a_reply_keeps_its_reservation_past_the_release_layer() {
    let state = server_state();
    let built = Arc::new(PassThroughState::new(&state).unwrap());
    let releases = Arc::new(Releases::default());
    let counted = Arc::clone(&releases);
    let routes = Arc::clone(&built.routes);
    let reply = service_fn(move |request: Request<Body>| {
        reserve(request.extensions());
        let (_routes, mut held) = routes.bound(request.extensions()).unwrap();
        let recorded: Arc<BudgetReleaser> = Arc::<Releases>::clone(&counted);
        held.releaser = recorded;
        let body = Response::new(Body::from("chunk"));
        async move { Ok::<_, Infallible>(held.attach(body)) }
    });
    let layer = BudgetReleaseLayer {
        releaser: Arc::clone(&releases),
        tasks: TaskTracker::new(),
    };
    let request = Request::new(Body::empty());
    let response = layer.layer(reply).oneshot(request).await;
    let mut streamed = response.unwrap().into_body();
    assert_eq!(releases.0.load(Ordering::SeqCst), 0);
    let hint = (streamed.size_hint().exact(), streamed.is_end_stream());
    assert_eq!(hint, (Some(5), false));
    let frame = poll_fn(|cx| Pin::new(&mut streamed).poll_frame(cx)).await;
    assert_eq!(frame.unwrap().unwrap().into_data().unwrap(), "chunk");
    assert!(streamed.is_end_stream());
    drop(streamed);
    let tracker = &state.shared.http.tracker;
    tracker.close();
    timeout(Duration::from_secs(5), tracker.wait())
        .await
        .unwrap();
    assert_eq!(releases.0.load(Ordering::SeqCst), 1);
}
