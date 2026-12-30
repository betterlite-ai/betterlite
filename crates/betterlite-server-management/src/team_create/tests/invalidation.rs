use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::ports::{
    AuthInvalidationCache, DeferredDelete, RedisMarker, SpendCounterCache,
};
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_cache::backend::BackendError;
use betterlite_config::sections::member_row_write::Settings as MemberSettings;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_redis::redis_cache_admin::RedisAdminError;
use betterlite_redis::redis_cache_values::error::RedisCacheValuesError;

use crate::member_row_write::fixtures::budgets::FakeBudget;
use crate::team_create::ports::TeamCreateBackend as _;
use crate::team_create::postgres::PostgresTeamCreate;
use crate::team_member_add_service::MEMBER_ADD_TX_TIMEOUT;

#[derive(Default)]
struct RecordingAuth {
    deletes: Mutex<Vec<String>>,
}

#[async_trait]
impl AuthInvalidationCache for RecordingAuth {
    fn redis_handle(&self, _key: &str) -> Option<Arc<dyn RedisMarker>> {
        None
    }

    fn management_ttl(&self) -> f64 {
        60.0
    }

    async fn write_management(
        &self,
        _key: &str,
        _payload: &Json,
        _ttl: Option<f64>,
    ) -> Result<(), InvalidationError> {
        Ok(())
    }

    fn delete_sync(&self, key: &str) -> Result<(), InvalidationError> {
        let mut deletes = self.deletes.lock().unwrap_or_else(PoisonError::into_inner);
        deletes.push(key.to_owned());
        drop(deletes);
        Ok(())
    }

    async fn delete_async(&self, _key: &str) -> Result<(), InvalidationError> {
        Ok(())
    }

    async fn delete_pre_call(&self, _key: &str) -> Result<DeferredDelete, InvalidationError> {
        Ok(DeferredDelete::Unqueued)
    }

    fn delete_memory(&self, _key: &str) -> Result<(), BackendError> {
        Ok(())
    }

    fn delete_redis(&self, _key: &str) -> Result<(), RedisAdminError> {
        Ok(())
    }
}

struct NoSpend;

#[async_trait]
impl SpendCounterCache for NoSpend {
    fn redis_handle(&self) -> Option<Arc<dyn RedisMarker>> {
        None
    }

    fn set_memory(&self, _key: &str, _value: f64, _ttl: f64) -> Result<(), BackendError> {
        Ok(())
    }

    async fn set_redis(
        &self,
        _key: &str,
        _value: f64,
        _ttl: f64,
    ) -> Result<(), RedisCacheValuesError> {
        Ok(())
    }

    async fn delete_redis(&self, _key: &str) -> Result<(), RedisAdminError> {
        Ok(())
    }
}

struct SilentTransport;

#[async_trait]
impl InvalidationTransport for SilentTransport {
    async fn publish(&self, _cache_key: &str, _new_value: Option<f64>, _ttl: Option<f64>) {}

    async fn evict_and_broadcast(&self, _cache_keys: &[String], _local: &dyn LocalEviction) {}
}

#[tokio::test]
async fn access_group_cache_invalidation_evicts_each_key() {
    let auth = Arc::new(RecordingAuth::default());
    let cache = AuthInvalidation {
        auth: Arc::<RecordingAuth>::clone(&auth),
        usage: None,
        spend: Arc::new(NoSpend),
        transport: Arc::new(SilentTransport),
        clock: Arc::new(SystemClock),
        access_group_ttl: 60.0,
    };
    let store = PostgresStore { pool: None };
    let member_settings = MemberSettings {
        max_internal_user_budget: None,
        internal_user_budget_duration: None,
    };
    let budget = FakeBudget::resolving(None);
    let availability = Availability::default();
    let backend = PostgresTeamCreate {
        store: &store,
        reader: &store,
        cache: Some(&cache),
        member_settings: &member_settings,
        member_params: None,
        member_budget: &budget,
        availability: &availability,
        timeout: MEMBER_ADD_TX_TIMEOUT,
    };
    backend
        .invalidate_access_groups(&[String::from("ag-1"), String::from("ag-2")])
        .await
        .expect("the cache invalidation");
    let mut deleted = auth.deletes.lock().expect("the delete log").clone();
    deleted.sort();
    assert_eq!(
        deleted,
        [
            String::from("access_group_id:ag-1"),
            String::from("access_group_id:ag-2")
        ]
    );
}
