#![cfg(test)]

use std::future::pending;
use std::sync::Arc;
use std::sync::mpsc::sync_channel;
use std::thread;
use std::time::Duration;

use futures_util::FutureExt as _;
use tokio::runtime::Builder;
use tokio::sync::oneshot;

use super::super::support::{Harness, dual_cache};
use super::probe_manager;
use crate::db_object_sync::settings_reloads::secret_manager::RetireWorkerError;

#[test]
fn cancelling_an_owner_with_a_pending_retirement_keeps_the_current_thread_runtime_moving() {
    let (done, finished) = sync_channel(1);
    let outer = thread::Builder::new()
        .name("cancellation-runner".to_owned())
        .spawn(move || {
            let runtime = Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("the current-thread runtime builds");
            runtime.block_on(cancelled_owner_shutdown());
            let _sent = done.send(());
        })
        .expect("the cancellation runner starts");
    finished
        .recv_timeout(Duration::from_secs(5))
        .expect("cancelling the owner does not block the current-thread runtime");
    outer.join().expect("the cancellation runner finishes");
}

async fn cancelled_owner_shutdown() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let lifecycle = reloads.lifecycle_owner();
    let (gate_sender, gate) = oneshot::channel();
    let (manager, probe) = probe_manager(Some(gate));
    *harness.lookup.manager.write().unwrap() = Some(Arc::new(manager));
    reloads.retirement.preflight().unwrap();
    reloads.reloader.lock().await.control.drop_active_manager();
    assert!(super::retired_off_runtime(probe).await);
    let mut future = Box::pin(async move {
        let _held = reloads;
        pending::<()>().await;
    });
    assert!(future.as_mut().now_or_never().is_none());
    drop(future);
    super::check_shutdown_waits(lifecycle.shutdown(), gate_sender).await;
}

#[tokio::test]
async fn a_second_lifecycle_owner_reports_the_worker_already_joined() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let first = reloads.lifecycle_owner();
    let second = reloads.lifecycle_owner();
    drop(reloads);
    first
        .shutdown()
        .await
        .expect("the first owner joins the worker");
    assert!(matches!(
        second.shutdown().await,
        Err(RetireWorkerError::Closed)
    ));
}
