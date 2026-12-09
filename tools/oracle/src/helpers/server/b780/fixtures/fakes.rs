use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::clock::InvalidationClock;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::ports::{
    AuthInvalidationCache, DeferredDelete, RedisMarker, SpendCounterCache,
};
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_cache::backend::BackendError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_models::decisions::Json;
use betterlite_redis::redis_cache_admin::RedisAdminError;
use betterlite_redis::redis_cache_values::error::RedisCacheValuesError;
use betterlite_server_spend::key_spend_reset::error::{KeySpendResetError, ResetDatabaseError};
use betterlite_server_spend::key_spend_reset::ports::{KeyRows, ResetClock, ResetTeams};
use betterlite_server_spend::key_spend_reset::record::{KeyRecord, UpdatedKey};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde::Serialize;
use serde_json::Value;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

// Every write the handler makes, in the JSON the Python helper records alongside it.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Event {
    Find {
        hashed: String,
    },
    SpendWrite {
        hashed: String,
        spend: f64,
    },
    WindowWrite {
        hashed: String,
        windows: Value,
    },
    TeamRead {
        team_id: String,
    },
    Memory {
        key: String,
        value: f64,
        ttl: f64,
    },
    Redis {
        key: String,
        value: f64,
        ttl: f64,
    },
    Publish {
        key: String,
        value: Option<f64>,
        ttl: Option<f64>,
    },
    Evict {
        hashed: String,
    },
}

#[derive(Default)]
pub(crate) struct EventLog {
    events: Mutex<Vec<Event>>,
}

impl EventLog {
    pub(crate) fn record(&self, event: Event) {
        lock(&self.events).push(event);
    }

    pub(crate) fn events(&self) -> Vec<Event> {
        lock(&self.events).clone()
    }
}

fn injected(message: &str) -> KeySpendResetError {
    KeySpendResetError::Database(ResetDatabaseError::Decode(serde_json::Error::io(
        io::Error::other(message.to_owned()),
    )))
}

pub(crate) struct FakeRows {
    pub(crate) record: Option<KeyRecord>,
    pub(crate) updated: Option<UpdatedKey>,
    pub(crate) fail_find: bool,
    pub(crate) fail_windows: bool,
    pub(crate) log: Arc<EventLog>,
}

#[async_trait]
impl KeyRows for FakeRows {
    async fn find_key(&self, hashed: &str) -> Result<Option<KeyRecord>, KeySpendResetError> {
        self.log.record(Event::Find {
            hashed: hashed.to_owned(),
        });
        if self.fail_find {
            return Err(injected("injected find failure"));
        }
        Ok(self.record.clone())
    }

    async fn set_spend(
        &self,
        hashed: &str,
        spend: Decimal,
    ) -> Result<Option<UpdatedKey>, KeySpendResetError> {
        let amount = spend
            .to_f64()
            .ok_or(KeySpendResetError::SpendOutOfRange(spend))?;
        self.log.record(Event::SpendWrite {
            hashed: hashed.to_owned(),
            spend: amount,
        });
        Ok(self.updated.clone())
    }

    async fn set_budget_limits(
        &self,
        hashed: &str,
        limits: &str,
    ) -> Result<(), KeySpendResetError> {
        let windows: Value = serde_json::from_str(limits).map_err(KeySpendResetError::Json)?;
        self.log.record(Event::WindowWrite {
            hashed: hashed.to_owned(),
            windows,
        });
        if self.fail_windows {
            return Err(injected("injected window write failure"));
        }
        Ok(())
    }
}

pub(crate) struct FakeTeams {
    pub(crate) team: Option<LiteLLMTeamTableCachedObj>,
    pub(crate) log: Arc<EventLog>,
}

#[async_trait]
impl ResetTeams for FakeTeams {
    async fn team(&self, team_id: &str) -> Result<LiteLLMTeamTableCachedObj, KeySpendResetError> {
        self.log.record(Event::TeamRead {
            team_id: team_id.to_owned(),
        });
        self.team.clone().ok_or_else(|| {
            KeySpendResetError::Team(TeamLookupError::TeamNotFound {
                team_id: team_id.to_owned(),
            })
        })
    }
}

pub(crate) struct FakeSpend {
    pub(crate) fail_redis: bool,
    pub(crate) log: Arc<EventLog>,
}

#[async_trait]
impl SpendCounterCache for FakeSpend {
    fn redis_handle(&self) -> Option<Arc<dyn RedisMarker>> {
        None
    }

    fn set_memory(&self, key: &str, value: f64, ttl: f64) -> Result<(), BackendError> {
        let memory = Event::Memory {
            key: key.to_owned(),
            value,
            ttl,
        };
        self.log.record(memory);
        Ok(())
    }

    async fn set_redis(
        &self,
        key: &str,
        value: f64,
        ttl: f64,
    ) -> Result<(), RedisCacheValuesError> {
        self.log.record(Event::Redis {
            key: key.to_owned(),
            value,
            ttl,
        });
        if self.fail_redis {
            Err(RedisCacheValuesError::TtlOutOfRange { seconds: ttl })
        } else {
            Ok(())
        }
    }

    async fn delete_redis(&self, _key: &str) -> Result<(), RedisAdminError> {
        Ok(())
    }
}

pub(crate) struct FakeTransport {
    pub(crate) log: Arc<EventLog>,
}

#[async_trait]
impl InvalidationTransport for FakeTransport {
    async fn publish(&self, cache_key: &str, new_value: Option<f64>, ttl: Option<f64>) {
        self.log.record(Event::Publish {
            key: cache_key.to_owned(),
            value: new_value,
            ttl,
        });
    }

    async fn evict_and_broadcast(&self, _cache_keys: &[String], _local: &dyn LocalEviction) {}
}

// The local half of B734's eviction: the delete is the event, its outcome is always the source's best-effort success.
pub(crate) struct RecordingAuth {
    pub(crate) log: Arc<EventLog>,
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
        self.log.record(Event::Evict {
            hashed: key.to_owned(),
        });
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

#[derive(Clone, Copy)]
pub(crate) struct FixedClock {
    pub(crate) at: DateTime<Utc>,
}

impl ResetClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.at
    }
}

impl InvalidationClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.at
    }
}
