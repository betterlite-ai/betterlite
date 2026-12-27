use std::collections::BTreeMap;
use std::error::Error as _;
use std::io;
use std::iter::successors;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use betterlite_server_ops::coord_redis_boot::{
    env_refs::CoordSecretLookup as _, error::CoordRedisError,
};
use tokio::sync::{AcquireError, Semaphore, mpsc as async_mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::config_boot::test_support::secret_lookup;
use crate::db_config_overlay::environ::{SettingsSecrets, Workers, lookup_error, off_runtime};
use crate::db_config_overlay::error::OverlayError;

const WAIT: Duration = Duration::from_secs(10);

#[test]
fn settings_lookup_keeps_the_worker_start_io_error() {
    let error = lookup_error(OverlayError::WorkerStart {
        source: io::Error::from_raw_os_error(11),
    });
    let start = successors(error.source(), |&cause| cause.source())
        .find_map(|cause| cause.downcast_ref::<io::Error>())
        .unwrap();
    assert_eq!(start.raw_os_error(), Some(11));
}

#[tokio::test]
async fn settings_lookup_distinguishes_a_closed_pool_from_a_missing_result() {
    let secrets = SettingsSecrets {
        lookup: Arc::new(secret_lookup(None)),
        workers: Arc::new(Workers {
            slots: Arc::new(Semaphore::new(1)),
            live: Mutex::new(Vec::new()),
            drain: Mutex::new(None),
        }),
    };
    secrets.workers.slots.close();
    let error = secrets
        .get_secret(&BTreeMap::new(), "CACHE_HOST")
        .await
        .unwrap_err();
    assert!(
        successors(error.source(), |&cause| cause.source()).any(|cause| cause.is::<AcquireError>())
    );
}

#[test]
fn settings_lookup_reports_a_worker_without_a_result() {
    assert!(matches!(
        lookup_error(OverlayError::WorkerUnavailable),
        CoordRedisError::LookupMissing
    ));
}

// one submitted lookup that records its start and waits for the test's release token
fn spawn_lookup(
    tasks: &mut JoinSet<Result<(), OverlayError>>,
    workers: &Arc<Workers>,
    started: &async_mpsc::Sender<()>,
    released: &Arc<Mutex<mpsc::Receiver<()>>>,
    count: &Arc<AtomicUsize>,
) {
    let task_workers = Arc::clone(workers);
    let task_started = started.clone();
    let task_released = Arc::clone(released);
    let task_count = Arc::clone(count);
    tasks.spawn(async move {
        off_runtime(&task_workers, move || {
            task_count.fetch_add(1, Ordering::Relaxed);
            let _started = task_started.try_send(());
            let _released = task_released
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .recv();
        })
        .await
    });
}

// two permits, four submissions: the last two wait for a worker to finish
#[tokio::test]
async fn workers_bound_the_live_threads() {
    let workers = Arc::new(Workers {
        slots: Arc::new(Semaphore::new(2)),
        live: Mutex::new(Vec::new()),
        drain: Mutex::new(None),
    });
    let (started, mut started_reading) = async_mpsc::channel(8);
    let (release, released_rx) = mpsc::sync_channel::<()>(4);
    let released = Arc::new(Mutex::new(released_rx));
    let count = Arc::new(AtomicUsize::new(0));
    let mut tasks = JoinSet::new();
    spawn_lookup(&mut tasks, &workers, &started, &released, &count);
    spawn_lookup(&mut tasks, &workers, &started, &released, &count);
    spawn_lookup(&mut tasks, &workers, &started, &released, &count);
    spawn_lookup(&mut tasks, &workers, &started, &released, &count);
    started_reading.recv().await.unwrap();
    started_reading.recv().await.unwrap();
    let early = timeout(Duration::from_millis(200), started_reading.recv()).await;
    assert_eq!(early.unwrap_or(None), None);
    release.send(()).unwrap();
    release.send(()).unwrap();
    release.send(()).unwrap();
    release.send(()).unwrap();
    let joined = timeout(Duration::from_secs(10), tasks.join_all())
        .await
        .unwrap();
    assert_eq!(joined.len(), 4);
    assert_eq!(count.load(Ordering::Relaxed), 4);
    workers.shutdown().await.unwrap();
}

// a later submission records its handle without pruning the canceled worker still running, so shutdown joins both
#[tokio::test]
async fn shutdown_joins_a_canceled_worker_after_a_later_submission() {
    let workers = Arc::new(Workers {
        slots: Arc::new(Semaphore::new(2)),
        live: Mutex::new(Vec::new()),
        drain: Mutex::new(None),
    });
    let (started, mut started_reading) = async_mpsc::channel(1);
    let (release, released_rx) = mpsc::sync_channel::<()>(1);
    let finished = Arc::new(AtomicBool::new(false));
    let task_workers = Arc::clone(&workers);
    let task_finished = Arc::clone(&finished);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        off_runtime(&task_workers, move || {
            let _started = started.try_send(());
            let _released = released_rx.recv();
            task_finished.store(true, Ordering::Relaxed);
        })
        .await
    });
    started_reading.recv().await.unwrap();
    tasks.abort_all();
    let canceled = tasks.join_next().await.unwrap().unwrap_err();
    assert!(canceled.is_cancelled());
    off_runtime(&workers, || {}).await.unwrap();
    let (done, mut done_reading) = oneshot::channel();
    let shutdown_workers = Arc::clone(&workers);
    tasks.spawn(async move {
        shutdown_workers.shutdown().await?;
        let _sent = done.send(());
        Ok(())
    });
    let early = timeout(Duration::from_millis(200), &mut done_reading).await;
    let _timed_out = early.unwrap_err();
    release.send(()).unwrap();
    timeout(WAIT, &mut done_reading).await.unwrap().unwrap();
    assert!(finished.load(Ordering::Relaxed));
}

// shutdown awaits a join thread of its own, so the runtime keeps running other tasks while a canceled worker is still inside its lookup
#[tokio::test]
async fn shutdown_leaves_the_runtime_free_while_the_joins_wait() {
    let workers = Arc::new(Workers {
        slots: Arc::new(Semaphore::new(1)),
        live: Mutex::new(Vec::new()),
        drain: Mutex::new(None),
    });
    let (started, mut started_reading) = async_mpsc::channel(1);
    let (release, released_rx) = mpsc::sync_channel::<()>(1);
    let finished = Arc::new(AtomicBool::new(false));
    let task_workers = Arc::clone(&workers);
    let task_finished = Arc::clone(&finished);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        off_runtime(&task_workers, move || {
            let _started = started.try_send(());
            let _released = released_rx.recv();
            task_finished.store(true, Ordering::Relaxed);
        })
        .await
    });
    started_reading.recv().await.unwrap();
    tasks.abort_all();
    let canceled = tasks.join_next().await.unwrap().unwrap_err();
    assert!(canceled.is_cancelled());
    let (done, mut done_reading) = oneshot::channel();
    let shutdown_workers = Arc::clone(&workers);
    tasks.spawn(async move {
        shutdown_workers.shutdown().await?;
        let _sent = done.send(());
        Ok(())
    });
    sleep(Duration::from_millis(50)).await;
    assert!(done_reading.try_recv().is_err());
    assert!(!finished.load(Ordering::Relaxed));
    release.send(()).unwrap();
    timeout(WAIT, &mut done_reading).await.unwrap().unwrap();
    assert!(finished.load(Ordering::Relaxed));
}

// dropping the last owner leaves a canceled worker running: the shutdown path is the one that joins it
#[tokio::test]
async fn workers_drop_does_not_wait_for_a_canceled_worker() {
    let workers = Arc::new(Workers {
        slots: Arc::new(Semaphore::new(1)),
        live: Mutex::new(Vec::new()),
        drain: Mutex::new(None),
    });
    let (started, mut started_reading) = async_mpsc::channel(1);
    let (release, released_rx) = mpsc::sync_channel::<()>(1);
    let (finished, finished_reading) = mpsc::sync_channel::<()>(1);
    let task_workers = Arc::clone(&workers);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        off_runtime(&task_workers, move || {
            let _started = started.try_send(());
            let _released = released_rx.recv();
            let _sent = finished.send(());
        })
        .await
    });
    started_reading.recv().await.unwrap();
    tasks.abort_all();
    let canceled = tasks.join_next().await.unwrap().unwrap_err();
    assert!(canceled.is_cancelled());
    let (dropped, dropped_reading) = mpsc::sync_channel::<()>(1);
    let dropping = thread::Builder::new()
        .name("b8379-drop-workers".to_owned())
        .spawn(move || {
            drop(workers);
            let _sent = dropped.send(());
        })
        .unwrap();
    dropped_reading.recv_timeout(WAIT).unwrap();
    assert!(matches!(
        finished_reading.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    release.send(()).unwrap();
    dropping.join().unwrap();
    finished_reading.recv_timeout(WAIT).unwrap();
}

// a canceled shutdown leaves its joiner stored, so the next call waits on that drain instead of reporting the blocked worker done
#[tokio::test]
async fn canceled_shutdown_leaves_the_drain_for_the_next_call() {
    let workers = Arc::new(Workers {
        slots: Arc::new(Semaphore::new(1)),
        live: Mutex::new(Vec::new()),
        drain: Mutex::new(None),
    });
    let (started, mut started_reading) = async_mpsc::channel(1);
    let (release, released_rx) = mpsc::sync_channel::<()>(1);
    let finished = Arc::new(AtomicBool::new(false));
    let task_workers = Arc::clone(&workers);
    let task_finished = Arc::clone(&finished);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        off_runtime(&task_workers, move || {
            let _started = started.try_send(());
            let _released = released_rx.recv();
            task_finished.store(true, Ordering::Relaxed);
        })
        .await
    });
    started_reading.recv().await.unwrap();
    let expired = timeout(Duration::from_millis(200), workers.shutdown()).await;
    let _still_running = expired.unwrap_err();
    assert!(workers.drain.lock().unwrap().is_some());
    let (done, mut done_reading) = oneshot::channel();
    let second_workers = Arc::clone(&workers);
    tasks.spawn(async move {
        second_workers.shutdown().await?;
        let _sent = done.send(());
        Ok(())
    });
    let early = timeout(Duration::from_millis(200), &mut done_reading).await;
    let _timed_out = early.unwrap_err();
    release.send(()).unwrap();
    timeout(WAIT, &mut done_reading).await.unwrap().unwrap();
    drop(tasks.join_all().await);
    assert!(finished.load(Ordering::Relaxed));
}

// a retried shutdown takes the workers tracked after the drain it reuses, so it cannot report success while a newer worker runs
#[tokio::test]
async fn shutdown_retry_drains_a_worker_submitted_after_the_drain_started() {
    let workers = Arc::new(Workers {
        slots: Arc::new(Semaphore::new(2)),
        live: Mutex::new(Vec::new()),
        drain: Mutex::new(None),
    });
    let (started, mut started_reading) = async_mpsc::channel(2);
    let (release, released_rx) = mpsc::sync_channel::<()>(2);
    let released = Arc::new(Mutex::new(released_rx));
    let count = Arc::new(AtomicUsize::new(0));
    let mut tasks = JoinSet::new();
    spawn_lookup(&mut tasks, &workers, &started, &released, &count);
    started_reading.recv().await.unwrap();
    let expired = timeout(Duration::from_millis(200), workers.shutdown()).await;
    let _still_running = expired.unwrap_err();
    spawn_lookup(&mut tasks, &workers, &started, &released, &count);
    started_reading.recv().await.unwrap();
    let (done, mut done_reading) = oneshot::channel();
    let second_workers = Arc::clone(&workers);
    tasks.spawn(async move {
        second_workers.shutdown().await?;
        let _sent = done.send(());
        Ok(())
    });
    let early = timeout(Duration::from_millis(200), &mut done_reading).await;
    let _timed_out = early.unwrap_err();
    release.send(()).unwrap();
    let midway = timeout(Duration::from_millis(200), &mut done_reading).await;
    let _still_blocked = midway.unwrap_err();
    release.send(()).unwrap();
    timeout(WAIT, &mut done_reading).await.unwrap().unwrap();
    drop(tasks.join_all().await);
    assert_eq!(count.load(Ordering::Relaxed), 2);
}

// a finished drain covers none of the workers tracked after it, so the next shutdown starts a fresh join
#[tokio::test]
async fn shutdown_after_a_finished_drain_joins_a_later_worker() {
    let workers = Arc::new(Workers {
        slots: Arc::new(Semaphore::new(1)),
        live: Mutex::new(Vec::new()),
        drain: Mutex::new(None),
    });
    workers.shutdown().await.unwrap();
    let (started, mut started_reading) = async_mpsc::channel(1);
    let (release, released_rx) = mpsc::sync_channel::<()>(1);
    let finished = Arc::new(AtomicBool::new(false));
    let task_workers = Arc::clone(&workers);
    let task_finished = Arc::clone(&finished);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        off_runtime(&task_workers, move || {
            let _started = started.try_send(());
            let _released = released_rx.recv();
            task_finished.store(true, Ordering::Relaxed);
        })
        .await
    });
    started_reading.recv().await.unwrap();
    tasks.abort_all();
    let canceled = tasks.join_next().await.unwrap().unwrap_err();
    assert!(canceled.is_cancelled());
    let (done, mut done_reading) = oneshot::channel();
    let second_workers = Arc::clone(&workers);
    tasks.spawn(async move {
        second_workers.shutdown().await?;
        let _sent = done.send(());
        Ok(())
    });
    let early = timeout(Duration::from_millis(200), &mut done_reading).await;
    let _timed_out = early.unwrap_err();
    release.send(()).unwrap();
    timeout(WAIT, &mut done_reading).await.unwrap().unwrap();
    drop(tasks.join_all().await);
    assert!(finished.load(Ordering::Relaxed));
}
