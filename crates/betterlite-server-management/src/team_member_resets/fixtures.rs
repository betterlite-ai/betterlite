use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::{Counter, LiteLLMTeamMembership, MembershipBudget};
use betterlite_redis::redis_cache_values::error::RedisCacheValuesError;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use rust_decimal::Decimal;

use super::error::ResetDatabaseError;
use super::ports::{
    ResetAccess, ResetInvalidation, ResetMembershipDb, ResetTeamDefaults, ResetTeams,
};
use super::service::{BudgetResetResponse, MemberResets, SpendResetResponse};
use super::value::ResetTarget;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// a team row with the metadata member tests seed; the caller's roster decides team admin access
pub fn team_object(
    team_id: &str,
    metadata: Option<BTreeMap<String, JsonData>>,
) -> LiteLLMTeamTableCachedObj {
    let team = serde_json::json!({"team_id": team_id, "metadata": metadata});
    serde_json::from_value(team).expect("the test team row")
}

// the membership row as the spend include and the plain budget read hand it over
pub fn membership_object(
    user_id: &str,
    team_id: &str,
    spend: Option<Decimal>,
    budget_id: Option<&str>,
    max_budget: Option<Decimal>,
) -> LiteLLMTeamMembership {
    let budget = max_budget.map(|limit| {
        MembershipBudget::Base(LiteLLMBudgetTable {
            budget_id: budget_id.map(str::to_owned),
            soft_budget: None,
            max_budget: Some(limit),
            max_parallel_requests: None,
            tpm_limit: None,
            rpm_limit: None,
            tpd_limit: None,
            model_max_budget: None,
            budget_duration: None,
            allowed_models: None,
            temp_budget_increase: None,
            temp_budget_expiry: None,
        })
    });
    LiteLLMTeamMembership {
        user_id: user_id.to_owned(),
        team_id: team_id.to_owned(),
        budget_id: budget_id.map(str::to_owned),
        spend: Counter(spend),
        total_spend: Counter(Some(Decimal::ZERO)),
        litellm_budget_table: budget,
    }
}

pub struct FakeTeams {
    pub team: Option<LiteLLMTeamTableCachedObj>,
    pub reads: Mutex<Vec<String>>,
}

impl FakeTeams {
    #[must_use]
    pub fn new(team: Option<LiteLLMTeamTableCachedObj>) -> Self {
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
        *lock(&self.calls) += 1;
        Ok(self.allowed)
    }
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
    pub fn new(membership: Option<LiteLLMTeamMembership>) -> Self {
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
    pub fn failing_writes(mut self) -> Self {
        self.fail_writes = true;
        self
    }

    fn written(&self) -> Result<(), ResetDatabaseError> {
        if self.fail_writes {
            return Err(ResetDatabaseError {
                message: "injected membership write failure".to_owned(),
            });
        }
        Ok(())
    }

    #[must_use]
    pub fn spend(&self) -> Option<Decimal> {
        lock(&self.membership).as_ref().and_then(|row| row.spend.0)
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
        self.written()?;
        lock(&self.spend_writes).push(spend);
        if let Some(row) = lock(&self.membership).as_mut() {
            row.spend = Counter(Some(spend));
        }
        Ok(())
    }

    async fn set_budget_id(
        &self,
        _user_id: &str,
        _team_id: &str,
        budget_id: Option<&str>,
    ) -> Result<(), ResetDatabaseError> {
        self.written()?;
        lock(&self.budget_writes).push(budget_id.map(str::to_owned));
        if let Some(row) = lock(&self.membership).as_mut() {
            row.budget_id = budget_id.map(str::to_owned);
        }
        Ok(())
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
    pub fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            counter: Mutex::new(None),
            fail: false,
        }
    }

    #[must_use]
    pub fn failing(mut self) -> Self {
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

// Every collaborator a test or helper drives, and the service over them.
pub struct Harness {
    pub teams: FakeTeams,
    pub access: FakeAccess,
    pub db: FakeDb,
    pub defaults: FakeDefaults,
    pub invalidation: FakeInvalidation,
    pub database: bool,
}

impl Harness {
    #[must_use]
    pub fn new(
        team: Option<LiteLLMTeamTableCachedObj>,
        membership: Option<LiteLLMTeamMembership>,
    ) -> Self {
        Self {
            teams: FakeTeams::new(team),
            access: FakeAccess::new(true),
            db: FakeDb::new(membership),
            defaults: FakeDefaults::new(None),
            invalidation: FakeInvalidation::new(),
            database: true,
        }
    }

    pub async fn spend(
        &self,
        caller: &TeamCaller,
        team_id: &str,
        user_id: &str,
        target: ResetTarget,
    ) -> Result<SpendResetResponse, super::error::ResetError> {
        let database: Option<&dyn ResetMembershipDb> = self.database.then_some(&self.db);
        let resets = MemberResets {
            database,
            teams: &self.teams,
            access: &self.access,
            defaults: &self.defaults,
            invalidation: &self.invalidation,
        };
        resets.reset_spend(caller, team_id, user_id, target).await
    }

    pub async fn budget(
        &self,
        caller: &TeamCaller,
        team_id: &str,
        user_id: &str,
    ) -> Result<BudgetResetResponse, super::error::ResetError> {
        let database: Option<&dyn ResetMembershipDb> = self.database.then_some(&self.db);
        let resets = MemberResets {
            database,
            teams: &self.teams,
            access: &self.access,
            defaults: &self.defaults,
            invalidation: &self.invalidation,
        };
        resets.reset_budget(caller, team_id, user_id).await
    }
}
