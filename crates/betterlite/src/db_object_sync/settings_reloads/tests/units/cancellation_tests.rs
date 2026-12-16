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
            runtime.block_on(async {
                cancelled_reload_owner().await;
                shutdown_waits_for_retirement().await;
            });
            let _sent = done.send(());
        })
        .expect("the cancellation runner starts");
    finished
        .recv_timeout(Duration::from_secs(5))
        .expect("cancelling the owner does not block the current-thread runtime");
    outer.join().expect("the cancellation runner finishes");
}

async fn cancelled_reload_owner() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let (gate_sender, gate) = oneshot::channel();
    let (manager, probe) = probe_manager(Some(gate));
    *harness.lookup.manager.write().unwrap() = Some(Arc::new(manager));
    reloads.retirement.preflight().unwrap();
    reloads.reloader.lock().await.control.drop_active_manager();
    probe.finished.await.unwrap();
    let mut future = Box::pin(async move {
        let _held = reloads;
        pending::<()>().await;
    });
    assert!(future.as_mut().now_or_never().is_none());
    drop(future);
    gate_sender.send(()).unwrap();
}

async fn shutdown_waits_for_retirement() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let (gate_sender, gate) = oneshot::channel();
    let (manager, probe) = probe_manager(Some(gate));
    *harness.lookup.manager.write().unwrap() = Some(Arc::new(manager));
    reloads.retirement.preflight().unwrap();
    reloads.reloader.lock().await.control.drop_active_manager();
    probe.finished.await.unwrap();
    super::check_shutdown_waits(reloads.shutdown(), gate_sender).await;
}
