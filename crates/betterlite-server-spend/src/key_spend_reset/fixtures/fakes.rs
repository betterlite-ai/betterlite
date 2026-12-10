use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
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
    pub calls: Mutex<i64>,
}

impl FakeClock {
    #[must_use]
    pub const fn new(base: DateTime<Utc>) -> Self {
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
        drop(calls);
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

pub struct FakeRows {
    pub record: Option<KeyRecord>,
    pub updated: Option<UpdatedKey>,
    pub log: Arc<EventLog>,
}

impl FakeRows {
    #[must_use]
    pub fn new(record: Option<KeyRecord>, log: Arc<EventLog>) -> Self {
        Self {
            record,
            updated: Some(UpdatedKey::default()),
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
        Ok(())
    }
}

pub struct FakeTeams {
    pub team: Option<LiteLLMTeamTableCachedObj>,
    pub log: Arc<EventLog>,
}

impl FakeTeams {
    #[must_use]
    pub const fn new(team: Option<LiteLLMTeamTableCachedObj>, log: Arc<EventLog>) -> Self {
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
            KeySpendResetError::Team(TeamLookupError::TeamNotFound {
                team_id: team_id.to_owned(),
            })
        })
    }
}

pub struct FakeEviction {
    pub failing: bool,
    pub log: Arc<EventLog>,
}

impl FakeEviction {
    #[must_use]
    pub const fn new(log: Arc<EventLog>) -> Self {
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
            return Err(KeySpendResetError::Database(ResetDatabaseError::Decode(
                serde_json::Error::io(io::Error::other("injected eviction failure")),
            )));
        }
        Ok(())
    }
}
