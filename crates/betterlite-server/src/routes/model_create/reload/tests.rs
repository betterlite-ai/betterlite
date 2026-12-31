#![cfg(test)]

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_block::reload::WriteReload as _;
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;
use rstest::rstest;

use super::SyncReload;
use crate::proxy_router::handle::RouterHandle;
use crate::routes::tests::empty_config;

#[derive(Default)]
struct CountingSync {
    calls: AtomicUsize,
}

impl DeploymentSyncPort for CountingSync {
    fn add_deployment(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}

// a model write reloads the serving router only when one is installed
#[rstest]
#[case::router_installed(true, 1)]
#[case::no_router(false, 0)]
#[tokio::test]
async fn automatic_router_pipeline_behaviors(
    #[case] installed: bool,
    #[case] expected_calls: usize,
) {
    let built = installed.then(|| {
        let parts = RouterParts::from_config(&empty_config(), false, RouterConstruction::default());
        ProxyRouter::build(parts).unwrap()
    });
    let handle = RouterHandle::new(built);
    let sync = CountingSync::default();
    let mut reload = SyncReload {
        router: &handle,
        sync: &sync,
    };
    let outcome = reload.reload_after_write().await;
    assert_eq!(sync.calls.load(Ordering::SeqCst), expected_calls);
    assert!(outcome.still_desired.is_none());
    assert!(outcome.live_after.is_none());
}
