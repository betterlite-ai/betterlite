#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::BundledCatalog;

use super::Slot;
use crate::server::shared_state::shared;
use crate::spend::runtime::tests::support::{parts_with, pricing};
use crate::spend::runtime::{SpendRuntime, SpendRuntimeSettings};

#[tokio::test]
async fn spend_runtime_slot_reads_the_shared_runtime() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("")
    .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let shared = shared(BundledCatalog::default().get(), client, BTreeMap::new()).unwrap();
    let empty = Slot::new(&config, &shared);
    assert!(empty.runtime.get().is_none());
    let environment = BTreeMap::new();
    let settings =
        SpendRuntimeSettings::from_policy(&config.sections.spend_storage, &environment).unwrap();
    let runtime = SpendRuntime::new(settings, parts_with(pricing())).unwrap();
    let stored = shared.spend_runtime.get_or_init(|| Arc::clone(&runtime));
    assert!(Arc::ptr_eq(stored, &runtime));
    let slot = Slot::new(&config, &shared);
    assert!(Arc::ptr_eq(&slot.runtime, &shared.spend_runtime));
    assert!(Arc::ptr_eq(&empty.runtime, &shared.spend_runtime));
    assert!(Arc::ptr_eq(slot.runtime.get().unwrap(), &runtime));
}
