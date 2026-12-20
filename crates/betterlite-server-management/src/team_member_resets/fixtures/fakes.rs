use std::collections::BTreeSet;
use std::io;
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::{Counter, LiteLLMTeamMembership};
use betterlite_redis::redis_cache_values::error::RedisCacheValuesError;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use rust_decimal::Decimal;

use crate::team_member_resets::error::ResetDatabaseError;
use crate::team_member_resets::ports::{
    ResetAccess, ResetInvalidation, ResetMembershipDb, ResetTeamDefaults, ResetTeams,
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

pub struct FakeTeams {
    pub team: Option<LiteLLMTeamTableCachedObj>,
    pub reads: Mutex<Vec<String>>,
}

impl FakeTeams {
    #[must_use]
    pub const fn new(team: Option<LiteLLMTeamTableCachedObj>) -> Self {
        Self {
            team,
            reads: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl ResetTeams for FakeTeams {
    async fn team(&self, team_id: &str) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        lock(&self.reads).push(team_id.to_owned());
        self.team
            .clone()
            .ok_or_else(|| TeamLookupError::TeamNotFound {
                team_id: team_id.to_owned(),
            })
    }
}

pub struct FakeAccess {
    pub allowed: bool,
    pub calls: Mutex<usize>,
}

impl FakeAccess {
    #[must_use]
    pub const fn new(allowed: bool) -> Self {
        Self {
            allowed,
            calls: Mutex::new(0),
        }
    }
}

#[async_trait]
impl ResetAccess for FakeAccess {
    async fn allows(
        &self,
        _caller: &TeamCaller,
        _team: &LiteLLMTeamTableCachedObj,
    ) -> Result<bool, TeamAccessError> {
        let mut calls = lock(&self.calls);
        *calls = calls.saturating_add(1);
        drop(calls);
        Ok(self.allowed)
    }
}

// The membership write both trait methods share; the gate runs once, then the row and the log change.
#[derive(Clone, Copy)]
enum MemberWrite<'link> {
    Spend(Decimal),
    Budget(Option<&'link str>),
}

pub struct FakeDb {
    pub membership: Mutex<Option<LiteLLMTeamMembership>>,
    pub budgets: Mutex<BTreeSet<String>>,
    pub spend_writes: Mutex<Vec<Decimal>>,
    pub budget_writes: Mutex<Vec<Option<String>>>,
    pub budget_reads: Mutex<Vec<String>>,
    pub member_reads: Mutex<Vec<bool>>,
    pub fail_writes: bool,
}

impl FakeDb {
    #[must_use]
    pub const fn new(membership: Option<LiteLLMTeamMembership>) -> Self {
        Self {
            membership: Mutex::new(membership),
            budgets: Mutex::new(BTreeSet::new()),
            spend_writes: Mutex::new(Vec::new()),
            budget_writes: Mutex::new(Vec::new()),
            budget_reads: Mutex::new(Vec::new()),
            member_reads: Mutex::new(Vec::new()),
            fail_writes: false,
        }
    }

    #[must_use]
    pub fn with_budgets(mut self, budgets: &[&str]) -> Self {
        let ids = budgets.iter().map(|id| (*id).to_owned()).collect();
        self.budgets = Mutex::new(ids);
        self
    }

    #[must_use]
    pub const fn failing_writes(mut self) -> Self {
        self.fail_writes = true;
        self
    }

    fn written(&self) -> Result<(), ResetDatabaseError> {
        if self.fail_writes {
            return Err(ResetDatabaseError::Decode(serde_json::Error::io(
                io::Error::other("injected membership write failure"),
            )));
        }
        Ok(())
    }

    #[must_use]
    pub fn spend(&self) -> Option<Decimal> {
        let membership = lock(&self.membership);
        let spend = membership.as_ref()?.spend.0;
        drop(membership);
        spend
    }

    fn record(&self, write: MemberWrite<'_>) -> Result<(), ResetDatabaseError> {
        self.written()?;
        match write {
            MemberWrite::Spend(spend) => {
                lock(&self.spend_writes).push(spend);
                if let Some(row) = lock(&self.membership).as_mut() {
                    row.spend = Counter(Some(spend));
                }
            }
            MemberWrite::Budget(budget_id) => {
                lock(&self.budget_writes).push(budget_id.map(str::to_owned));
                if let Some(row) = lock(&self.membership).as_mut() {
                    row.budget_id = budget_id.map(str::to_owned);
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl ResetMembershipDb for FakeDb {
    async fn membership(
        &self,
        user_id: &str,
        team_id: &str,
        with_budget: bool,
    ) -> Result<Option<LiteLLMTeamMembership>, ResetDatabaseError> {
        lock(&self.member_reads).push(with_budget);
        let mut row = lock(&self.membership)
            .clone()
            .filter(|row| row.user_id == user_id && row.team_id == team_id);
        if let Some(found) = row.as_mut()
            && !with_budget
        {
            found.litellm_budget_table = None;
        }
        Ok(row)
    }

    async fn set_spend(
        &self,
        _user_id: &str,
        _team_id: &str,
        spend: Decimal,
    ) -> Result<(), ResetDatabaseError> {
        self.record(MemberWrite::Spend(spend))
    }

    async fn set_budget_id(
        &self,
        _user_id: &str,
        _team_id: &str,
        budget_id: Option<&str>,
    ) -> Result<(), ResetDatabaseError> {
        self.record(MemberWrite::Budget(budget_id))
    }

    async fn budget_exists(&self, budget_id: &str) -> Result<bool, ResetDatabaseError> {
        lock(&self.budget_reads).push(budget_id.to_owned());
        Ok(lock(&self.budgets).contains(budget_id))
    }
}

// B10151's two helpers as the fixture route wires them; the production adapter calls the real ones.
pub struct FakeDefaults {
    pub default_budget_id: Option<String>,
}

impl FakeDefaults {
    #[must_use]
    pub fn new(default_budget_id: Option<&str>) -> Self {
        Self {
            default_budget_id: default_budget_id.map(str::to_owned),
        }
    }
}

impl ResetTeamDefaults for FakeDefaults {
    fn default_budget_id(&self, _team: &LiteLLMTeamTableCachedObj) -> Option<String> {
        self.default_budget_id.clone()
    }

    fn budget_source(&self, budget_id: Option<&str>, default_budget_id: Option<&str>) -> String {
        if budget_id.is_some() && budget_id != default_budget_id {
            return "custom".to_owned();
        }
        if default_budget_id.is_some() {
            return "team_default".to_owned();
        }
        "none".to_owned()
    }
}

pub struct FakeInvalidation {
    pub calls: Mutex<Vec<Option<Decimal>>>,
    pub counter: Mutex<Option<Decimal>>,
    pub fail: bool,
}

impl FakeInvalidation {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            counter: Mutex::new(None),
            fail: false,
        }
    }

    #[must_use]
    pub const fn failing(mut self) -> Self {
        self.fail = true;
        self
    }
}

impl Default for FakeInvalidation {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ResetInvalidation for FakeInvalidation {
    async fn member_spend(
        &self,
        _user_id: &str,
        _team_id: &str,
        new_spend: Option<Decimal>,
    ) -> Result<(), InvalidationError> {
        lock(&self.calls).push(new_spend);
        if let Some(spend) = new_spend {
            *lock(&self.counter) = Some(spend);
        }
        if self.fail {
            return Err(InvalidationError::SpendResetUnavailable(Box::new(
                RedisCacheValuesError::TtlOutOfRange { seconds: 60.0_f64 },
            )));
        }
        Ok(())
    }
}
