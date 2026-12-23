#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use tokio_util::task::TaskTracker;

use super::{ServingRouter, config_router, standby_router};
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::router::ProxyRouter;
use crate::proxy_router::tests::router_from_config;
use crate::routes::tests::{empty_config, state_for};

const MAPPED_CONFIG: &str = "
model_list:
  - model_name: mapped
    litellm_params:
      model: openai/gpt-4o-mini
    model_info:
      id: mapped-id
";

fn load_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(MAPPED_CONFIG)
    .expect("the mapped config loads")
}

#[tokio::test]
async fn standby_waits_for_the_first_read() {
    let tasks = TaskTracker::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let serving = ServingRouter {
        installed: Arc::new(RouterHandle::new(None)),
        standby: standby_router(&tasks, move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Some(Arc::new(router_from_config(&load_config(), false)))
        }),
    };
    tasks.close();
    tasks.wait().await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(serving.standby.peek().is_none());
    let first = serving.current().await.expect("the standby router builds");
    let second = serving
        .current()
        .await
        .expect("the standby router is shared");
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn installed_router_skips_the_standby() {
    let tasks = TaskTracker::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let serving = ServingRouter {
        installed: Arc::new(RouterHandle::new(Some(router_from_config(
            &load_config(),
            false,
        )))),
        standby: standby_router(&tasks, move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Some(Arc::new(router_from_config(&load_config(), false)))
        }),
    };
    tasks.close();
    tasks.wait().await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(serving.standby.peek().is_none());
    let held = serving
        .installed
        .get()
        .expect("the installed router is held");
    let current = serving
        .current()
        .await
        .expect("the installed router answers");
    assert!(Arc::ptr_eq(&current, &held));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(serving.standby.peek().is_none());
}

#[tokio::test]
async fn router_installed_later_replaces_the_standby() {
    let tasks = TaskTracker::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let installed = Arc::new(RouterHandle::new(None));
    let serving = ServingRouter {
        installed: Arc::clone(&installed),
        standby: standby_router(&tasks, move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Some(Arc::new(router_from_config(&load_config(), false)))
        }),
    };
    let first = serving.current().await.expect("the standby router builds");
    assert!(installed.install(router_from_config(&load_config(), false)));
    let second = serving
        .current()
        .await
        .expect("the installed router answers");
    let held = installed.get().expect("the installed router is held");
    assert!(!Arc::ptr_eq(&first, &second));
    assert!(Arc::ptr_eq(&second, &held));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn failed_standby_reads_as_no_router() {
    let tasks = TaskTracker::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let serving = ServingRouter {
        installed: Arc::new(RouterHandle::new(None)),
        standby: standby_router(&tasks, move || {
            counter.fetch_add(1, Ordering::SeqCst);
            None::<Arc<ProxyRouter>>
        }),
    };
    assert!(serving.current().await.is_none());
    assert!(serving.current().await.is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn configured_standby_is_the_config_router() {
    let state = state_for(&load_config());
    let serving = ServingRouter::configured(&state, |_| {});
    let current = serving.current().await.expect("the config router builds");
    assert!(current.catalog_snapshot().model_names.contains("mapped"));
    assert!(state.shared.router.get().is_none());
}

#[test]
fn config_router_builds_an_empty_model_list() {
    let state = state_for(&empty_config());
    let _built = config_router(&state).expect("an empty model list still builds a router");
}
