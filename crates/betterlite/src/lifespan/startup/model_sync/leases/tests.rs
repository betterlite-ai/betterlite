#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::spend_queue::{
    DEFAULT_LOCK_TTL_ENV, DEFAULT_LOCK_TTL_SECONDS, SpendQueueError,
};
use rstest::rstest;

use super::{SpendLeasesError, spend_leases};

#[tokio::test]
async fn spend_leases_without_redis_skip_the_lock() {
    let leases = spend_leases(None, &BTreeMap::new()).unwrap();
    assert!(leases.manager.cache.is_none());
    let acquired = leases
        .manager
        .acquire_lock("spend_log_cleanup_job", None, true)
        .await;
    assert_eq!(acquired, None);
    assert!(leases.events.get().is_none());
    // the manager's PipelineSlot holds the other handle on the same slot
    assert_eq!(Arc::strong_count(&leases.events), 2);
}

#[test]
fn spend_leases_mint_a_new_owner_each_time() {
    let environment = BTreeMap::new();
    let first = spend_leases(None, &environment).unwrap();
    let second = spend_leases(None, &environment).unwrap();
    assert_ne!(first.manager.pod_id, second.manager.pod_id);
}

#[rstest]
#[case::set(Some("120"), Some(120_i64))]
#[case::unset(None, Some(DEFAULT_LOCK_TTL_SECONDS))]
#[case::empty(Some(""), Some(DEFAULT_LOCK_TTL_SECONDS))]
#[case::not_a_number(Some("soon"), None)]
fn spend_leases_read_the_lock_ttl(#[case] text: Option<&str>, #[case] expected: Option<i64>) {
    let environment: BTreeMap<String, String> = text
        .map(|value| (DEFAULT_LOCK_TTL_ENV.to_owned(), value.to_owned()))
        .into_iter()
        .collect();
    let leases = spend_leases(None, &environment);
    match expected {
        Some(ttl) => assert_eq!(leases.unwrap().manager.default_ttl_seconds, ttl),
        None => assert!(matches!(
            leases,
            Err(SpendLeasesError::Settings(SpendQueueError::Environment(_)))
        )),
    }
}
