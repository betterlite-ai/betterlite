use super::super::super::{AdmittedKeyStore as _, KeyReadFailure, testing::key};
use super::super::LiveAdmittedKeyStore;
use async_trait::async_trait;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::auth_invalidation::{clock::InvalidationClock, error::InvalidationError};
use betterlite_auth::auth_key_lookup::{
    KeyLookups,
    cache::{KeyCache, KeyCacheWriter},
    reader::{KeyReader, KeySource},
};
use betterlite_auth::auth_user_lookup::{
    cache::{UserCache, UserCacheError},
    cadence::{Cadence, WallClock},
    error::UserLookupError,
    lookup::UserLookup,
    ports::{BudgetResetCalculator, NoDefaultTeams, PortError},
    rows::UserCreateData,
    store::{UserStore, UserStoreResult},
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::combined_key_read::{error::KeyReadError, view::CombinedKeyView};
use betterlite_db::database_failures::gate::{
    DbLookupStallTracker, LoopBoundSemaphore, SystemClock,
};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, Utc};
use opentelemetry::trace::SpanContext;
use rstest::rstest;
use std::sync::{Arc, Mutex};
use tokio_util::task::TaskTracker;

#[derive(Default)]
struct Backend {
    calls: Mutex<Vec<String>>,
}
impl InvalidationClock for Backend {
    fn now(&self) -> DateTime<Utc> {
        "2026-03-04T05:06:07Z".parse().unwrap()
    }
}
#[async_trait]
impl KeyCache for Backend {
    async fn read_key(&self, hashed_token: &str) -> Option<UserAPIKeyAuth> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("cache:{hashed_token}"));
        Some(key(r#"{"user_id":"cached"}"#).unwrap())
    }
}
#[async_trait]
impl KeyCacheWriter for Backend {
    async fn write_key(
        &self,
        _hashed_token: &str,
        _auth: &mut UserAPIKeyAuth,
    ) -> Result<(), InvalidationError> {
        panic!("a missing row cannot be cached")
    }
}
#[async_trait]
impl KeySource for Backend {
    async fn read_key(
        &self,
        hashed_token: &str,
        use_writer: bool,
        _span: Option<SpanContext>,
    ) -> Result<Option<CombinedKeyView>, KeyReadError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("database:{hashed_token}:{use_writer}"));
        Ok(None)
    }
}
#[async_trait]
impl UserCache for Backend {
    async fn read(&self, key: &str) -> Result<Option<LiteLLMUserTable>, UserCacheError> {
        self.calls.lock().unwrap().push(format!("user-cache:{key}"));
        Ok(None)
    }
    async fn write(
        &self,
        _key: &str,
        _user: &LiteLLMUserTable,
        _ttl: f64,
    ) -> Result<(), UserCacheError> {
        panic!("a missing user cannot be cached")
    }
    fn management_ttl(&self) -> f64 {
        60.0
    }
}
#[async_trait]
impl UserStore for Backend {
    async fn find_by_id(
        &self,
        user_id: &str,
        use_writer: bool,
    ) -> UserStoreResult<Option<JsonData>> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("user:{user_id}:{use_writer}"));
        Ok(None)
    }
    async fn find_by_sso_id(&self, _id: &str) -> UserStoreResult<Option<JsonData>> {
        panic!("no SSO lookup")
    }
    async fn find_by_email(&self, _email: &str) -> UserStoreResult<Option<JsonData>> {
        panic!("no email lookup")
    }
    async fn create(&self, _data: UserCreateData) -> UserStoreResult<JsonData> {
        panic!("admission must not create owners")
    }
    async fn update_sso_user_id(&self, _id: &str, _sso: &str) -> UserStoreResult<()> {
        panic!("no SSO write")
    }
    async fn backfill_null_email(&self, _id: &str, _email: &str) -> UserStoreResult<()> {
        panic!("no email write")
    }
    async fn reread_for_backfill(&self, _id: &str) -> UserStoreResult<Option<LiteLLMUserTable>> {
        panic!("no backfill")
    }
}
impl BudgetResetCalculator for Backend {
    fn reset_time(&self, _duration: &str) -> Result<Timestamp, PortError> {
        Err(PortError::new("no created budget"))
    }
}

#[rstest]
#[case::cache(false)]
#[case::database(true)]
#[tokio::test]
async fn production_adapter_reads(#[case] fresh: bool) {
    let backend = Arc::new(Backend::default());
    let reader = KeyReader {
        source: Arc::<Backend>::clone(&backend),
        reconnect: None,
        gate: Arc::new(LoopBoundSemaphore {
            value: 1,
            slot: Mutex::new(None),
        }),
        tracker: Arc::new(DbLookupStallTracker {
            clock: SystemClock,
            last_hit: Mutex::new(None),
        }),
        tasks: TaskTracker::new(),
        default_deadline_seconds: 5.0,
    };
    let keys = KeyLookups {
        reader: Some(Arc::new(reader)),
        cache: Arc::<Backend>::clone(&backend),
        writer: Arc::<Backend>::clone(&backend),
        permissions: None,
    };
    let users = UserLookup {
        cache: Arc::<Backend>::clone(&backend),
        store: Some(Arc::<Backend>::clone(&backend)),
        cadence: Arc::new(Cadence::new(10, Arc::new(WallClock))),
        db_cache_expiry: 0,
        budget_reset: Arc::<Backend>::clone(&backend),
        enrollment: Arc::new(NoDefaultTeams),
        tasks: TaskTracker::new(),
        defaults: None,
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    };
    let database = PostgresStore { pool: None };
    let mut store = LiveAdmittedKeyStore {
        keys: &keys,
        users: &users,
        database: Some(&database),
        clock: Backend::default(),
    };
    assert!(store.has_database());
    assert_eq!(
        store.now(),
        "2026-03-04T05:06:07Z".parse::<DateTime<Utc>>().unwrap()
    );
    let result = store.key_by_hash("hash", fresh).await;
    if fresh {
        assert!(matches!(result, Err(KeyReadFailure::Refused)));
    } else {
        assert_eq!(key_identity(&result.unwrap()).user_id, Some("cached"));
    }
    assert!(matches!(
        store.user_by_id("owner").await,
        Err(UserLookupError::NotFound(_))
    ));
    assert_eq!(
        *backend.calls.lock().unwrap(),
        [
            if fresh {
                "database:hash:true"
            } else {
                "cache:hash"
            },
            "user-cache:owner",
            "user:owner:false"
        ]
    );
    store.database = None;
    assert!(!store.has_database());
}
