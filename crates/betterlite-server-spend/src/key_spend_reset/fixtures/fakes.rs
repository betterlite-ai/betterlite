use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::ports::{RedisMarker, SpendCounterCache};
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_cache::backend::BackendError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_redis::redis_cache_admin::RedisAdminError;
use betterlite_redis::redis_cache_values::error::RedisCacheValuesError;
use chrono::{DateTime, TimeDelta, Utc};
use rust_decimal::Decimal;

use crate::key_spend_reset::error::{KeySpendResetError, ResetDatabaseError};
use crate::key_spend_reset::ports::{KeyEviction, KeyRows, ResetClock, ResetTeams};
use crate::key_spend_reset::record::{KeyRecord, UpdatedKey};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

// The wall clock advance_one_key_budget_window reads; a step proves each window takes its own now.
pub struct FakeClock {
    pub base: DateTime<Utc>,
    pub step_seconds: i64,
    calls: Mutex<i64>,
}

impl FakeClock {
    #[must_use]
    pub fn new(base: DateTime<Utc>) -> Self {
        Self {
            base,
            step_seconds: 0,
            calls: Mutex::new(0),
        }
    }

    #[must_use]
    pub const fn stepping(mut self, seconds: i64) -> Self {
        self.step_seconds = seconds;
        self
    }
}

impl ResetClock for FakeClock {
    fn now(&self) -> DateTime<Utc> {
        let mut calls = lock(&self.calls);
        let offset = self.step_seconds.saturating_mul(*calls);
        *calls = calls.saturating_add(1);
        let delta = TimeDelta::try_seconds(offset).unwrap_or_default();
        self.base.checked_add_signed(delta).unwrap_or(self.base)
    }
}

// Every write the handler makes, in one ordered list so a test can name the sequence it requires.
#[derive(Debug, Clone, PartialEq)]
pub enum ResetEvent {
    Find {
        hashed: String,
    },
    SpendWrite {
        hashed: String,
        spend: Decimal,
    },
    WindowWrite {
        hashed: String,
        limits: String,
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
pub struct EventLog {
    events: Mutex<Vec<ResetEvent>>,
}

impl EventLog {
    pub fn record(&self, event: ResetEvent) {
        lock(&self.events).push(event);
    }

    #[must_use]
    pub fn events(&self) -> Vec<ResetEvent> {
        lock(&self.events).clone()
    }
}

fn injected(stage: &str) -> KeySpendResetError {
    KeySpendResetError::Database(ResetDatabaseError::Decode(serde_json::Error::io(
        io::Error::other(format!("injected {stage} failure")),
    )))
}

pub struct FakeRows {
    pub record: Option<KeyRecord>,
    pub updated: Option<UpdatedKey>,
    pub fail_find: bool,
    pub fail_spend: bool,
    pub fail_windows: bool,
    pub log: Arc<EventLog>,
}

impl FakeRows {
    #[must_use]
    pub fn new(record: Option<KeyRecord>, log: Arc<EventLog>) -> Self {
        Self {
            record,
            updated: Some(UpdatedKey::default()),
            fail_find: false,
            fail_spend: false,
            fail_windows: false,
            log,
        }
    }
}

#[async_trait]
impl KeyRows for FakeRows {
    async fn find_key(&self, hashed: &str) -> Result<Option<KeyRecord>, KeySpendResetError> {
        self.log.record(ResetEvent::Find {
            hashed: hashed.to_owned(),
        });
        if self.fail_find {
            return Err(injected("find"));
        }
        Ok(self.record.clone())
    }

    async fn set_spend(
        &self,
        hashed: &str,
        spend: Decimal,
    ) -> Result<Option<UpdatedKey>, KeySpendResetError> {
        self.log.record(ResetEvent::SpendWrite {
            hashed: hashed.to_owned(),
            spend,
        });
        if self.fail_spend {
            return Err(injected("spend write"));
        }
        Ok(self.updated.clone())
    }

    async fn set_budget_limits(
        &self,
        hashed: &str,
        limits: &str,
    ) -> Result<(), KeySpendResetError> {
        self.log.record(ResetEvent::WindowWrite {
            hashed: hashed.to_owned(),
            limits: limits.to_owned(),
        });
        if self.fail_windows {
            return Err(injected("window write"));
        }
        Ok(())
    }
}

pub struct FakeTeams {
    pub team: Option<LiteLLMTeamTableCachedObj>,
    pub log: Arc<EventLog>,
}

impl FakeTeams {
    #[must_use]
    pub fn new(team: Option<LiteLLMTeamTableCachedObj>, log: Arc<EventLog>) -> Self {
        Self { team, log }
    }
}

#[async_trait]
impl ResetTeams for FakeTeams {
    async fn team(&self, team_id: &str) -> Result<LiteLLMTeamTableCachedObj, KeySpendResetError> {
        self.log.record(ResetEvent::TeamRead {
            team_id: team_id.to_owned(),
        });
        self.team.clone().ok_or_else(|| {
            KeySpendResetError::Team(
                betterlite_auth::auth_team_lookup::error::TeamLookupError::TeamNotFound {
                    team_id: team_id.to_owned(),
                },
            )
        })
    }
}

// The counter cache the invalidation owns: B734's tiers, failing only where a test asks.
pub struct FakeSpend {
    pub memory_fails: bool,
    pub redis_fails: bool,
    pub log: Arc<EventLog>,
}

impl FakeSpend {
    #[must_use]
    pub fn new(log: Arc<EventLog>) -> Self {
        Self {
            memory_fails: false,
            redis_fails: false,
            log,
        }
    }
}

#[async_trait]
impl SpendCounterCache for FakeSpend {
    fn redis_handle(&self, _key: &str) -> Option<Arc<dyn RedisMarker>> {
        None
    }

    fn set_memory(&self, key: &str, value: f64, ttl: f64) -> Result<(), BackendError> {
        self.log.record(ResetEvent::Memory {
            key: key.to_owned(),
            value,
            ttl,
        });
        if self.memory_fails {
            return Err(BackendError::Unsupported("injected memory failure"));
        }
        Ok(())
    }

    async fn set_redis(
        &self,
        key: &str,
        value: f64,
        ttl: f64,
    ) -> Result<(), RedisCacheValuesError> {
        self.log.record(ResetEvent::Redis {
            key: key.to_owned(),
            value,
            ttl,
        });
        if self.redis_fails {
            return Err(RedisCacheValuesError::TtlOutOfRange { seconds: ttl });
        }
        Ok(())
    }

    async fn delete_redis(&self, _key: &str) -> Result<(), RedisAdminError> {
        Ok(())
    }
}

pub struct FakeTransport {
    pub log: Arc<EventLog>,
}

impl FakeTransport {
    #[must_use]
    pub fn new(log: Arc<EventLog>) -> Self {
        Self { log }
    }
}

#[async_trait]
impl InvalidationTransport for FakeTransport {
    async fn publish(&self, cache_key: &str, new_value: Option<f64>, ttl: Option<f64>) {
        self.log.record(ResetEvent::Publish {
            key: cache_key.to_owned(),
            value: new_value,
            ttl,
        });
    }

    async fn evict_and_broadcast(&self, _cache_keys: &[String], _local: &dyn LocalEviction) {}
}

pub struct FakeEviction {
    pub failing: bool,
    pub log: Arc<EventLog>,
}

impl FakeEviction {
    #[must_use]
    pub fn new(log: Arc<EventLog>) -> Self {
        Self {
            failing: false,
            log,
        }
    }
}

#[async_trait]
impl KeyEviction for FakeEviction {
    async fn evict(&self, hashed: &str) -> Result<(), KeySpendResetError> {
        self.log.record(ResetEvent::Evict {
            hashed: hashed.to_owned(),
        });
        if self.failing {
            return Err(injected("eviction"));
        }
        Ok(())
    }
}
