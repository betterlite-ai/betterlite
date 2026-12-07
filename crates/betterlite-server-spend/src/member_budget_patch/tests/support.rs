use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::values::Amount;
use chrono::{DateTime, TimeZone as _, Utc};
use jiff::tz::TimeZoneDatabase;

use crate::budget_api::caller::Caller;
use crate::budget_api::row::BudgetRow;
use crate::budget_api::service::BudgetContext;
use crate::budget_api::store::{BudgetStore, BudgetStoreError};
use crate::budget_api::values::BudgetResetClock;
use crate::member_budget_patch::entity::{
    EntityBudgetContext, EntityBudgetData, handle_budget_for_entity,
};
use crate::member_budget_patch::error::MemberBudgetError;
use crate::member_budget_patch::fixtures::budget_row;
use crate::member_budget_patch::patch::{BudgetPatch, MemberBudgetPatchSource};
use crate::member_budget_patch::ports::{BudgetTable, BudgetWriteTx};
use crate::member_budget_patch::record::BudgetRecord;
use crate::member_budget_patch::upsert::MembershipTarget;

pub(crate) const RESET_1H: &str = "2030-01-01T01:00:00Z";

pub(crate) struct TestClock {
    now: DateTime<Utc>,
    settings: BudgetResetSettings,
    database: TimeZoneDatabase,
}

impl TestClock {
    pub(crate) fn new() -> Self {
        Self {
            now: Utc.with_ymd_and_hms(2030, 1, 1, 0, 30, 0).unwrap(),
            settings: BudgetResetSettings::default(),
            database: TimeZoneDatabase::none(),
        }
    }

    pub(crate) const fn clock(&self) -> BudgetResetClock<'_> {
        BudgetResetClock {
            now: self.now,
            settings: &self.settings,
            database: &self.database,
        }
    }
}

pub(crate) fn caller(user_id: Option<&str>) -> Caller {
    Caller {
        user_id: user_id.map(str::to_owned),
        user_role: Some(String::from("internal_user")),
        admin_view: false,
    }
}

pub(crate) fn patch(text: &str) -> BudgetPatch {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn values(text: &str) -> BTreeMap<String, JsonData> {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn source(text: &str) -> MemberBudgetPatchSource {
    MemberBudgetPatchSource::from_provided(&values(text)).unwrap()
}

pub(crate) fn record(text: &str) -> BudgetRecord {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn json(text: &str) -> JsonData {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn amount(text: &str) -> Amount {
    Amount(text.parse().unwrap())
}

pub(crate) fn member_target<'budget>(
    existing_budget_id: Option<&'budget str>,
    team_default_budget_id: Option<&'budget str>,
    shared_budget_ids: &'budget BTreeSet<String>,
) -> MembershipTarget<'budget> {
    MembershipTarget {
        team_id: "team",
        user_id: "member",
        existing_budget_id,
        team_default_budget_id,
        shared_budget_ids,
    }
}

pub(crate) fn shared_ids(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Event {
    Find(String),
    Create,
    Update(String),
    Disconnect,
    Connect(String),
}

#[derive(Default)]
struct FakeState {
    budgets: BTreeMap<String, BudgetRecord>,
    memberships: BTreeMap<(String, String), Option<String>>,
    events: Vec<Event>,
    created: Vec<BudgetPatch>,
    updates: Vec<(String, BudgetPatch)>,
}

fn membership_key() -> (String, String) {
    (String::from("member"), String::from("team"))
}

// The member write transaction, recording every budget and membership action the helpers issue.
#[derive(Default)]
pub(crate) struct FakeBudget {
    state: Mutex<FakeState>,
}

impl FakeBudget {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn seed_budget(&self, record: BudgetRecord) {
        self.state()
            .budgets
            .insert(record.budget_id.clone(), record);
    }

    pub(crate) fn seed_membership(&self, budget_id: Option<&str>) {
        self.state()
            .memberships
            .insert(membership_key(), budget_id.map(str::to_owned));
    }

    pub(crate) fn events(&self) -> Vec<Event> {
        self.state().events.clone()
    }

    pub(crate) fn created(&self) -> Vec<BudgetPatch> {
        self.state().created.clone()
    }

    pub(crate) fn updates(&self) -> Vec<(String, BudgetPatch)> {
        self.state().updates.clone()
    }

    pub(crate) fn budget(&self, budget_id: &str) -> Option<BudgetRecord> {
        self.state().budgets.get(budget_id).cloned()
    }

    pub(crate) fn membership(&self) -> Option<String> {
        self.state()
            .memberships
            .get(&membership_key())
            .cloned()
            .flatten()
    }

    fn state(&self) -> MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // One membership write: a connect records the id, a disconnect clears it and must find the row.
    fn write_membership(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: Option<&str>,
    ) -> Result<(), MemberBudgetError> {
        let key = (user_id.to_owned(), team_id.to_owned());
        let mut state = self.state();
        if let Some(linked_id) = budget_id {
            state.events.push(Event::Connect(linked_id.to_owned()));
            state.memberships.insert(key, Some(linked_id.to_owned()));
        } else {
            state.events.push(Event::Disconnect);
            state
                .memberships
                .remove(&key)
                .ok_or(MemberBudgetError::MissingRow)?;
        }
        // significant_drop_tightening cannot see that both branches hold the guard
        drop(state);
        Ok(())
    }
}

#[async_trait]
impl BudgetTable for FakeBudget {
    async fn find_unique(
        &self,
        budget_id: &str,
    ) -> Result<Option<BudgetRecord>, MemberBudgetError> {
        let mut state = self.state();
        state.events.push(Event::Find(budget_id.to_owned()));
        Ok(state.budgets.get(budget_id).cloned())
    }

    async fn create(&self, data: BudgetPatch) -> Result<BudgetRecord, MemberBudgetError> {
        let mut state = self.state();
        state.events.push(Event::Create);
        state.created.push(data.clone());
        let budget_id = match data.get("budget_id") {
            Some(JsonData::String(budget_id)) => budget_id.clone(),
            _ => String::from("created-budget"),
        };
        let row = budget_row(&budget_id);
        state.budgets.insert(budget_id, row.clone());
        drop(state);
        Ok(row)
    }

    async fn update(&self, budget_id: &str, data: BudgetPatch) -> Result<(), MemberBudgetError> {
        let mut state = self.state();
        state.events.push(Event::Update(budget_id.to_owned()));
        if !state.budgets.contains_key(budget_id) {
            return Err(MemberBudgetError::MissingRow);
        }
        state.updates.push((budget_id.to_owned(), data));
        drop(state);
        Ok(())
    }
}

#[async_trait]
impl BudgetWriteTx for FakeBudget {
    async fn disconnect_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), MemberBudgetError> {
        self.write_membership(user_id, team_id, None)
    }

    async fn connect_membership(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: &str,
    ) -> Result<(), MemberBudgetError> {
        self.write_membership(user_id, team_id, Some(budget_id))
    }
}

pub(crate) struct EntityOutcome {
    pub(crate) budget_id: Option<String>,
    pub(crate) created: Vec<BudgetPatch>,
    pub(crate) updates: Vec<(String, BTreeMap<String, JsonData>)>,
    pub(crate) events: Vec<Event>,
}

// Run handle_budget_for_entity over fresh fakes and hand back every observable effect.
pub(crate) async fn handle_entity(
    data: &EntityBudgetData,
    existing_budget_id: Option<&str>,
    budget_duration_cleared: bool,
    caller_id: Option<&str>,
) -> EntityOutcome {
    let table = FakeBudget::new();
    let store = FakeBudgetStore::new();
    let api_caller = caller(caller_id);
    let budget_context = BudgetContext {
        store: Some(&store),
        caller: &api_caller,
    };
    let reset_clock = TestClock::new();
    let clock = reset_clock.clock();
    let context = EntityBudgetContext {
        table: &table,
        budget: &budget_context,
        clock: &clock,
        budget_duration_cleared,
    };
    let budget_id = handle_budget_for_entity(data, existing_budget_id, &context)
        .await
        .unwrap();
    EntityOutcome {
        budget_id,
        created: table.created(),
        updates: store.updates(),
        events: table.events(),
    }
}

#[derive(Default)]
struct FakeStoreState {
    updates: Vec<(String, BTreeMap<String, JsonData>)>,
}

// B829's budget store behind BudgetContext, recording the updates the entity path hands it.
#[derive(Default)]
pub(crate) struct FakeBudgetStore {
    state: Mutex<FakeStoreState>,
}

impl FakeBudgetStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn updates(&self) -> Vec<(String, BTreeMap<String, JsonData>)> {
        self.state().updates.clone()
    }

    fn state(&self) -> MutexGuard<'_, FakeStoreState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn budget_api_row(budget_id: &str) -> BudgetRow {
    BudgetRow {
        budget_id: Some(budget_id.to_owned()),
        max_budget: None,
        soft_budget: None,
        max_parallel_requests: None,
        tpm_limit: None,
        rpm_limit: None,
        tpd_limit: None,
        model_max_budget: None,
        budget_duration: None,
        budget_reset_at: None,
        allowed_models: Some(Vec::new()),
        temp_budget_increase: None,
        temp_budget_expiry: None,
        created_at: String::from("2030-01-01T00:00:00Z"),
        created_by: String::from("seed"),
        updated_at: String::from("2030-01-01T00:00:00Z"),
        updated_by: String::from("seed"),
        organization: None,
        projects: None,
        keys: None,
        end_users: None,
        tags: None,
        model_access_groups: None,
        team_membership: None,
        organization_membership: None,
    }
}

#[async_trait]
impl BudgetStore for FakeBudgetStore {
    async fn create(
        &self,
        _values: BTreeMap<String, JsonData>,
    ) -> Result<BudgetRow, BudgetStoreError> {
        Err(BudgetStoreError::MissingRow)
    }

    async fn update(
        &self,
        budget_id: &str,
        values: BTreeMap<String, JsonData>,
    ) -> Result<Option<BudgetRow>, BudgetStoreError> {
        self.state().updates.push((budget_id.to_owned(), values));
        Ok(Some(budget_api_row(budget_id)))
    }

    async fn find_one(&self, _budget_id: &str) -> Result<Option<BudgetRow>, BudgetStoreError> {
        Ok(None)
    }

    async fn find_many(&self, _budget_ids: &[String]) -> Result<Vec<BudgetRow>, BudgetStoreError> {
        Ok(Vec::new())
    }

    async fn list(&self) -> Result<Vec<BudgetRow>, BudgetStoreError> {
        Ok(Vec::new())
    }

    async fn delete(&self, _budget_id: &str) -> Result<Option<BudgetRow>, BudgetStoreError> {
        Ok(None)
    }
}
