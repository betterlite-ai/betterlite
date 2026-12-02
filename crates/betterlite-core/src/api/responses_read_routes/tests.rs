#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::api::api_boundaries::ApiLimits;
use crate::api::responses_poll_state::access::{PollAccess, PollDenial};
use crate::api::responses_poll_state::cache::{PollingCache, PollingCacheError};
use crate::api::responses_poll_state::error::PollingError;
use crate::api::responses_poll_state::record::PolledResponse;
use crate::api::responses_poll_state::store::ResponsePollingStore;

use super::polling::{
    CANCEL_FAILED_DETAIL, DELETE_FAILED_DETAIL, GET_CACHE_DETAIL, MUTATION_CACHE_DETAIL,
    PollingRoute, PollingRouteError, PollingRouteStore, cancel_polled, delete_polled, get_polled,
};

const POLLING_ID: &str = "litellm_poll_get";
const CACHE_KEY: &str = "litellm:polling:response:litellm_poll_get";

fn record(status: &str) -> PolledResponse {
    IndexMap::from([
        ("id".to_owned(), Json::Text(POLLING_ID.to_owned())),
        ("object".to_owned(), Json::Text("response".to_owned())),
        ("status".to_owned(), Json::Text(status.to_owned())),
        ("output".to_owned(), Json::List(Vec::new())),
    ])
}

#[derive(Default)]
struct FakeStore {
    cache: bool,
    state: Mutex<Option<PolledResponse>>,
    delete_result: bool,
    cancel_result: bool,
    vanish_on_cancel: bool,
    deny: bool,
    events: Mutex<Vec<&'static str>>,
}

impl FakeStore {
    fn ready() -> Self {
        Self {
            cache: true,
            state: Mutex::new(Some(record("in_progress"))),
            delete_result: true,
            cancel_result: true,
            vanish_on_cancel: false,
            deny: false,
            events: Mutex::new(Vec::new()),
        }
    }

    fn events(&self) -> Vec<&'static str> {
        self.events.lock().unwrap().clone()
    }
}

#[async_trait]
impl PollingRouteStore for FakeStore {
    fn cache_configured(&self) -> bool {
        self.cache
    }

    async fn read(
        &self,
        _polling_id: &str,
        _access: PollAccess<'_>,
    ) -> Result<Option<PolledResponse>, PollingError> {
        self.events.lock().unwrap().push("read");
        if self.deny {
            return Err(PollingError::Forbidden(PollDenial::User));
        }
        Ok(self.state.lock().unwrap().clone())
    }

    async fn delete(&self, _polling_id: &str) -> Result<bool, PollingError> {
        self.events.lock().unwrap().push("delete");
        if self.delete_result {
            *self.state.lock().unwrap() = None;
        }
        Ok(self.delete_result)
    }

    async fn cancel(
        &self,
        _polling_id: &str,
        _access: PollAccess<'_>,
    ) -> Result<bool, PollingError> {
        self.events.lock().unwrap().push("cancel");
        if self.vanish_on_cancel {
            *self.state.lock().unwrap() = None;
            return Ok(true);
        }
        if self.cancel_result {
            if let Some(state) = self.state.lock().unwrap().as_mut() {
                state.insert("status".to_owned(), Json::Text("cancelled".to_owned()));
            }
        }
        Ok(self.cancel_result)
    }
}

struct FakeCache {
    values: Mutex<BTreeMap<String, Vec<u8>>>,
    fail_read: bool,
    fail_write: bool,
    fail_delete: bool,
}

impl FakeCache {
    fn new() -> Self {
        Self {
            values: Mutex::new(BTreeMap::new()),
            fail_read: false,
            fail_write: false,
            fail_delete: false,
        }
    }

    fn with_record(state: &PolledResponse) -> Self {
        let cache = Self::new();
        let encoded = serde_json::to_vec(state).unwrap();
        cache
            .values
            .lock()
            .unwrap()
            .insert(CACHE_KEY.to_owned(), encoded);
        cache
    }
}

#[async_trait]
impl PollingCache for FakeCache {
    async fn read(&self, key: &str) -> Result<Option<Vec<u8>>, PollingCacheError> {
        if self.fail_read {
            return Err(PollingCacheError::Read(String::from("boom")));
        }
        Ok(self.values.lock().unwrap().get(key).cloned())
    }

    async fn write(&self, key: &str, value: &str, _ttl: i64) -> Result<(), PollingCacheError> {
        if self.fail_write {
            return Err(PollingCacheError::Write(String::from("boom")));
        }
        self.values
            .lock()
            .unwrap()
            .insert(key.to_owned(), value.as_bytes().to_vec());
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<i64, PollingCacheError> {
        if self.fail_delete {
            return Err(PollingCacheError::Delete(String::from("boom")));
        }
        Ok(i64::from(self.values.lock().unwrap().remove(key).is_some()))
    }
}

fn real_store(cache: FakeCache) -> ResponsePollingStore {
    ResponsePollingStore {
        cache: Some(std::sync::Arc::new(cache)),
        ttl: 3600,
        limits: ApiLimits::default(),
    }
}

fn assert_detail<T>(result: Result<T, PollingRouteError>, status: u16, detail: &str)
where
    T: std::fmt::Debug,
{
    let error = result.expect_err("the route must fail");
    assert_eq!(error.status_code(), status);
    assert_eq!(error.detail(), detail);
}

#[tokio::test]
async fn polling_races() {
    literals();
    polling_absent_cache().await;
    missing_state().await;
    factory_order().await;
    denied_state().await;
    real_store_effects().await;
}

fn literals() {
    assert_eq!(
        PollingRoute::Get.cache_detail(),
        "Redis cache not configured. Polling requires Redis."
    );
    assert_eq!(
        PollingRoute::Delete.cache_detail(),
        "Redis cache not configured."
    );
    assert_eq!(
        PollingRoute::Cancel.cache_detail(),
        "Redis cache not configured."
    );
    assert_eq!(
        PollingRoute::Get.missing_detail("litellm_poll_x"),
        "Polling response litellm_poll_x not found or expired"
    );
    assert_eq!(
        PollingRoute::Delete.missing_detail("litellm_poll_x"),
        "Polling response litellm_poll_x not found"
    );
    assert_eq!(
        PollingRoute::Cancel.missing_detail("litellm_poll_x"),
        "Polling response litellm_poll_x not found"
    );
    assert_eq!(PollingRoute::Get.mutation_failed_detail(), None);
    assert_eq!(
        PollingRoute::Delete.mutation_failed_detail(),
        Some(DELETE_FAILED_DETAIL)
    );
    assert_eq!(
        PollingRoute::Cancel.mutation_failed_detail(),
        Some(CANCEL_FAILED_DETAIL)
    );
    assert_eq!(
        GET_CACHE_DETAIL,
        "Redis cache not configured. Polling requires Redis."
    );
    assert_eq!(MUTATION_CACHE_DETAIL, "Redis cache not configured.");
}

#[tokio::test]
async fn polling_absent_cache() {
    let store = FakeStore {
        cache: false,
        ..FakeStore::ready()
    };
    assert_detail(
        get_polled(&store, POLLING_ID, PollAccess::AuthDisabled).await,
        500,
        "Redis cache not configured. Polling requires Redis.",
    );
    assert_detail(
        delete_polled(&store, POLLING_ID, PollAccess::AuthDisabled).await,
        500,
        "Redis cache not configured.",
    );
    assert_detail(
        cancel_polled(&store, POLLING_ID, PollAccess::AuthDisabled).await,
        500,
        "Redis cache not configured.",
    );
    assert!(
        store.events().is_empty(),
        "no cache read runs without a cache"
    );
}

async fn missing_state() {
    let store = FakeStore {
        state: Mutex::new(None),
        ..FakeStore::ready()
    };
    assert_detail(
        get_polled(&store, POLLING_ID, PollAccess::AuthDisabled).await,
        404,
        "Polling response litellm_poll_get not found or expired",
    );
    assert_detail(
        delete_polled(&store, POLLING_ID, PollAccess::AuthDisabled).await,
        404,
        "Polling response litellm_poll_get not found",
    );
    assert_detail(
        cancel_polled(&store, POLLING_ID, PollAccess::AuthDisabled).await,
        404,
        "Polling response litellm_poll_get not found",
    );
    assert_eq!(store.events(), vec!["read", "read", "read"]);
}

async fn factory_order() {
    factory_get().await;
    factory_delete().await;
    factory_cancel().await;
    factory_failed_mutations().await;
    factory_vanished_reread().await;
}

async fn factory_get() {
    let store = FakeStore::ready();
    let state = get_polled(&store, POLLING_ID, PollAccess::AuthDisabled)
        .await
        .expect("the seeded state answers");
    assert_eq!(
        state.get("status"),
        Some(&Json::Text("in_progress".to_owned()))
    );
    assert_eq!(store.events(), vec!["read"]);
}

async fn factory_delete() {
    let store = FakeStore::ready();
    delete_polled(&store, POLLING_ID, PollAccess::AuthDisabled)
        .await
        .expect("the delete succeeds");
    assert_eq!(store.events(), vec!["read", "delete"]);
    assert!(store.state.lock().unwrap().is_none());
}

async fn factory_cancel() {
    let store = FakeStore::ready();
    let updated = cancel_polled(&store, POLLING_ID, PollAccess::AuthDisabled)
        .await
        .expect("the cancel succeeds")
        .expect("the reread answers");
    assert_eq!(store.events(), vec!["read", "cancel", "read"]);
    assert_eq!(
        updated.get("status"),
        Some(&Json::Text("cancelled".to_owned()))
    );
}

async fn factory_failed_mutations() {
    let store = FakeStore {
        delete_result: false,
        ..FakeStore::ready()
    };
    assert_detail(
        delete_polled(&store, POLLING_ID, PollAccess::AuthDisabled).await,
        500,
        "Failed to delete polling response",
    );
    assert_eq!(store.events(), vec!["read", "delete"]);

    let store = FakeStore {
        cancel_result: false,
        ..FakeStore::ready()
    };
    assert_detail(
        cancel_polled(&store, POLLING_ID, PollAccess::AuthDisabled).await,
        500,
        "Failed to cancel polling response",
    );
    assert_eq!(store.events(), vec!["read", "cancel"]);
}

async fn factory_vanished_reread() {
    let store = FakeStore {
        vanish_on_cancel: true,
        ..FakeStore::ready()
    };
    let updated = cancel_polled(&store, POLLING_ID, PollAccess::AuthDisabled)
        .await
        .expect("the vanished reread still succeeds");
    assert_eq!(updated, None);
    assert_eq!(store.events(), vec!["read", "cancel", "read"]);
}

async fn denied_state() {
    let store = FakeStore {
        deny: true,
        ..FakeStore::ready()
    };
    for result in [
        get_polled(&store, POLLING_ID, PollAccess::AuthDisabled)
            .await
            .err(),
        delete_polled(&store, POLLING_ID, PollAccess::AuthDisabled)
            .await
            .err(),
        cancel_polled(&store, POLLING_ID, PollAccess::AuthDisabled)
            .await
            .err(),
    ] {
        let error = result.expect("the denial fails the route");
        assert_eq!(error.status_code(), 403);
        assert!(matches!(
            error,
            PollingRouteError::Forbidden(PollDenial::User)
        ));
    }
}

async fn real_store_effects() {
    real_store_cached_get().await;
    real_store_absent().await;
    real_store_empty_object().await;
    real_store_delete_failure().await;
    real_store_write_failure().await;
    real_store_read_failure().await;
}

async fn real_store_cached_get() {
    let store = real_store(FakeCache::with_record(&record("in_progress")));
    let answer = get_polled(&store, POLLING_ID, PollAccess::AuthDisabled)
        .await
        .expect("the cached record answers");
    assert_eq!(
        answer.get("status"),
        Some(&Json::Text("in_progress".to_owned()))
    );
}

async fn real_store_absent() {
    let store = real_store(FakeCache::new());
    assert_detail(
        get_polled(&store, POLLING_ID, PollAccess::AuthDisabled).await,
        404,
        "Polling response litellm_poll_get not found or expired",
    );
}

async fn real_store_empty_object() {
    let mut empty = FakeCache::new();
    empty
        .values
        .lock()
        .unwrap()
        .insert(CACHE_KEY.to_owned(), b"{}".to_vec());
    let store = real_store(empty);
    assert_detail(
        get_polled(&store, POLLING_ID, PollAccess::AuthDisabled).await,
        404,
        "Polling response litellm_poll_get not found or expired",
    );
}

async fn real_store_delete_failure() {
    let cache = FakeCache::with_record(&record("in_progress"));
    let store = real_store(FakeCache {
        fail_delete: true,
        values: Mutex::new(cache.values.lock().unwrap().clone()),
        fail_read: false,
        fail_write: false,
    });
    let error = delete_polled(&store, POLLING_ID, PollAccess::AuthDisabled)
        .await
        .expect_err("a failing delete is an internal error");
    assert_eq!(error.status_code(), 500);
    assert!(matches!(
        error,
        PollingRouteError::Store(PollingError::Cache(_))
    ));
}

// a failing write leaves the status as it was, as async_set_cache swallows the exception
async fn real_store_write_failure() {
    let store = real_store(FakeCache {
        fail_write: true,
        values: Mutex::new(
            FakeCache::with_record(&record("in_progress"))
                .values
                .lock()
                .unwrap()
                .clone(),
        ),
        fail_read: false,
        fail_delete: false,
    });
    let updated = cancel_polled(&store, POLLING_ID, PollAccess::AuthDisabled)
        .await
        .expect("the swallowed write still answers")
        .expect("the unchanged state is reread");
    assert_eq!(
        updated.get("status"),
        Some(&Json::Text("in_progress".to_owned()))
    );
}

// a read that raises is an absent state, so GET answers 404 rather than an internal error
async fn real_store_read_failure() {
    let store = real_store(FakeCache {
        fail_read: true,
        ..FakeCache::new()
    });
    assert_detail(
        get_polled(&store, POLLING_ID, PollAccess::AuthDisabled).await,
        404,
        "Polling response litellm_poll_get not found or expired",
    );
}
