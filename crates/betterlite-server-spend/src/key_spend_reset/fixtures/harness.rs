use std::sync::Arc;

use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;

use super::caches::{FakeSpend, FakeTransport};
use super::fakes::{EventLog, FakeClock, FakeEviction, FakeRows, FakeTeams, ResetEvent};
use crate::key_spend_reset::ports::KeyRows;
use crate::key_spend_reset::record::KeyRecord;
use crate::key_spend_reset::service::KeySpendReset;

// One reset_key_spend_fn call over recording collaborators: the key row, its team and every cache tier.
pub struct Harness {
    pub rows: FakeRows,
    pub teams: FakeTeams,
    pub spend: FakeSpend,
    pub transport: FakeTransport,
    pub eviction: FakeEviction,
    pub clock: FakeClock,
    pub database: bool,
    pub timezone: TimeZoneDatabase,
    log: Arc<EventLog>,
}

impl Harness {
    #[must_use]
    pub fn new(record: Option<KeyRecord>) -> Self {
        let log = Arc::new(EventLog::default());
        Self {
            rows: FakeRows::new(record, Arc::clone(&log)),
            teams: FakeTeams::new(None, Arc::clone(&log)),
            spend: FakeSpend::new(Arc::clone(&log)),
            transport: FakeTransport::new(Arc::clone(&log)),
            eviction: FakeEviction::new(Arc::clone(&log)),
            clock: FakeClock::new(DateTime::UNIX_EPOCH),
            database: true,
            timezone: TimeZoneDatabase::from_env(),
            log,
        }
    }

    #[must_use]
    pub fn with_team(mut self, team: LiteLLMTeamTableCachedObj) -> Self {
        self.teams.team = Some(team);
        self
    }

    #[must_use]
    pub fn with_clock(mut self, now: DateTime<Utc>) -> Self {
        self.clock = FakeClock::new(now);
        self
    }

    #[must_use]
    pub const fn without_database(mut self) -> Self {
        self.database = false;
        self
    }

    #[must_use]
    pub fn events(&self) -> Vec<ResetEvent> {
        self.log.events()
    }

    #[must_use]
    pub fn service(&self) -> KeySpendReset<'_> {
        KeySpendReset {
            rows: self.database.then_some(&self.rows as &dyn KeyRows),
            teams: &self.teams,
            spend: &self.spend,
            transport: &self.transport,
            eviction: &self.eviction,
            clock: &self.clock,
            timezone: &self.timezone,
        }
    }
}
