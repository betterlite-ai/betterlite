use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::key_fields::values::Amount;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde_json::Number;

use crate::team_request_contracts::bulk_members::TeamMemberBudgetPatch;

use super::events::{EventLog, EventLogAccess as _};
use super::rows::{self, BudgetRow};
use crate::team_member_budgets::error::{MembershipDatabaseError, TeamMemberBudgetError};
use crate::team_member_budgets::input::{MemberBudgetWrite, NewBudgetRequest, UpdateBudgetRequest};
use crate::team_member_budgets::ports::{
    BudgetIdGenerator, MemberBudgetTeamSource, MemberBudgetTransaction, MemberBudgetTransactions,
    MemberBudgetWrites, TeamBudgetDefaults,
};
use crate::team_member_budgets::projection::BudgetLimits;

pub(crate) struct FakeTeams {
    pub(crate) log: EventLog,
    teams: Mutex<Vec<LiteLLMTeamTable>>,
}

impl FakeTeams {
    pub(crate) const fn new(log: EventLog) -> Self {
        Self {
            log,
            teams: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn add(&self, team: LiteLLMTeamTable) {
        let mut teams = self.teams.lock().expect("teams");
        teams.retain(|stored| stored.fields.base.team_id != team.fields.base.team_id);
        teams.push(team);
        drop(teams);
    }

    fn find(&self, team_id: &str) -> Option<LiteLLMTeamTable> {
        let teams = self.teams.lock().expect("teams");
        let found = teams
            .iter()
            .find(|team| team.fields.base.team_id == team_id)
            .cloned();
        drop(teams);
        found
    }
}

#[async_trait]
impl MemberBudgetTeamSource for FakeTeams {
    async fn find_team(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTable>, TeamMemberBudgetError> {
        self.log.record(format!("team:{team_id}"));
        Ok(self.find(team_id))
    }
}

pub(crate) struct MetadataDefaults;

impl TeamBudgetDefaults for MetadataDefaults {
    fn default_budget_id(&self, metadata: Option<&BTreeMap<String, JsonData>>) -> Option<String> {
        let entries = metadata?;
        match entries.get("team_member_budget_id") {
            Some(JsonData::String(budget_id)) => Some(budget_id.clone()),
            Some(
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::Array(_)
                | JsonData::Object(_),
            )
            | None => None,
        }
    }
}

pub(crate) struct FixedHex(pub(crate) String);

impl BudgetIdGenerator for FixedHex {
    fn hex(&self) -> String {
        self.0.clone()
    }
}

#[derive(Debug, Clone)]
pub(crate) enum WriteCall {
    Created(NewBudgetRequest),
    Updated(UpdateBudgetRequest),
}

#[derive(Default)]
pub(crate) struct RecordingWrites {
    calls: Mutex<Vec<WriteCall>>,
}

impl RecordingWrites {
    pub(crate) fn calls(&self) -> Vec<WriteCall> {
        let calls = self.calls.lock().expect("writes");
        let recorded = calls.clone();
        drop(calls);
        recorded
    }
}

#[async_trait]
impl MemberBudgetWrites for RecordingWrites {
    async fn new_budget(&self, request: NewBudgetRequest) -> Result<String, TeamMemberBudgetError> {
        self.calls
            .lock()
            .expect("writes")
            .push(WriteCall::Created(request));
        Ok("created-budget".to_owned())
    }

    async fn update_budget(
        &self,
        request: UpdateBudgetRequest,
    ) -> Result<String, TeamMemberBudgetError> {
        let budget_id = request.budget_id.clone();
        self.calls
            .lock()
            .expect("writes")
            .push(WriteCall::Updated(request));
        Ok(budget_id)
    }
}

#[derive(Clone, Default)]
struct MemoryState {
    memberships: Vec<StoredMembership>,
    budgets: BTreeMap<String, BudgetRow>,
    next_id: usize,
}

#[derive(Clone)]
struct StoredMembership {
    team: String,
    user: String,
    budget: Option<String>,
}

pub(crate) struct MemoryTables {
    log: EventLog,
    state: Arc<Mutex<MemoryState>>,
    pub(crate) fail_upsert: Arc<AtomicBool>,
}

impl MemoryTables {
    pub(crate) fn new(log: EventLog) -> Self {
        Self {
            log,
            state: Arc::new(Mutex::new(MemoryState::default())),
            fail_upsert: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn join(&self, team_id: &str, user_id: &str, budget: Option<&BudgetRow>) {
        if let Some(row) = budget {
            self.add_budget(row);
        }
        let mut state = self.state.lock().expect("state");
        state.memberships.push(StoredMembership {
            team: team_id.to_owned(),
            user: user_id.to_owned(),
            budget: budget.map(|row| row.budget_id.clone()),
        });
        drop(state);
    }

    pub(crate) fn budget_id(&self, team_id: &str, user_id: &str) -> Option<String> {
        self.memberships_of(team_id, user_id)
            .first()
            .and_then(|membership| membership.budget.clone())
    }

    pub(crate) fn budget(&self, budget_id: &str) -> Option<BudgetRow> {
        let state = self.state.lock().expect("state");
        let row = state.budgets.get(budget_id).cloned();
        drop(state);
        row
    }

    pub(crate) fn add_budget(&self, row: &BudgetRow) {
        let mut state = self.state.lock().expect("state");
        state.budgets.insert(row.budget_id.clone(), row.clone());
        drop(state);
    }

    pub(crate) fn membership_count(&self, team_id: &str, user_id: &str) -> usize {
        self.memberships_of(team_id, user_id).len()
    }

    fn memberships_of(&self, team_id: &str, user_id: &str) -> Vec<StoredMembership> {
        let state = self.state.lock().expect("state");
        let found: Vec<StoredMembership> = state
            .memberships
            .iter()
            .filter(|membership| membership.team == team_id && membership.user == user_id)
            .cloned()
            .collect();
        drop(state);
        found
    }
}

pub(crate) struct MemoryTransaction {
    log: EventLog,
    staged: Arc<Mutex<MemoryState>>,
    live: Arc<Mutex<MemoryState>>,
    fail_upsert: Arc<AtomicBool>,
}

#[async_trait]
impl MemberBudgetTransactions for MemoryTables {
    async fn begin(&self) -> Result<Box<dyn MemberBudgetTransaction>, TeamMemberBudgetError> {
        self.log.record("begin".to_owned());
        let staged = self.state.lock().expect("state").clone();
        Ok(Box::new(MemoryTransaction {
            log: Arc::clone(&self.log),
            staged: Arc::new(Mutex::new(staged)),
            live: Arc::clone(&self.state),
            fail_upsert: Arc::clone(&self.fail_upsert),
        }))
    }
}

#[async_trait]
impl MemberBudgetTransaction for MemoryTransaction {
    async fn memberships(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMTeamMembership>, TeamMemberBudgetError> {
        self.log
            .record(format!("read:{team_id}:{}", user_ids.join(",")));
        let state = self.staged.lock().expect("staged");
        let found: Vec<LiteLLMTeamMembership> = state
            .memberships
            .iter()
            .filter(|membership| membership.team == team_id && user_ids.contains(&membership.user))
            .map(|membership| {
                let budget = membership
                    .budget
                    .as_ref()
                    .and_then(|budget_id| state.budgets.get(budget_id));
                rows::membership(
                    team_id,
                    &membership.user,
                    membership.budget.as_deref(),
                    budget,
                )
            })
            .collect();
        drop(state);
        Ok(found)
    }

    async fn shared_budget_ids(
        &self,
        budget_ids: &BTreeSet<String>,
    ) -> Result<BTreeSet<String>, TeamMemberBudgetError> {
        self.log.record(format!(
            "shared:{}",
            budget_ids.iter().cloned().collect::<Vec<_>>().join(",")
        ));
        let state = self.staged.lock().expect("staged");
        let shared: BTreeSet<String> = budget_ids
            .iter()
            .filter(|budget_id| {
                state
                    .memberships
                    .iter()
                    .filter(|membership| membership.budget.as_deref() == Some(budget_id.as_str()))
                    .count()
                    > 1
            })
            .cloned()
            .collect();
        drop(state);
        Ok(shared)
    }

    async fn upsert_member(&self, write: &MemberBudgetWrite) -> Result<(), TeamMemberBudgetError> {
        self.log.record(format!("upsert:{}", write.user_id));
        if self.fail_upsert.load(Ordering::Relaxed) {
            return Err(injected_failure());
        }
        let values = patch_values(&write.patch);
        if values.is_empty() {
            return Ok(());
        }
        let mut state = self.staged.lock().expect("staged");
        let existing = state.memberships.iter().position(|membership| {
            membership.team == write.team_id && membership.user == write.user_id
        });
        let existing_budget_id = write.existing_budget_id.clone();
        let shared = existing_budget_id.as_ref().is_some_and(|budget_id| {
            write.team_default_budget_id.as_ref() == Some(budget_id)
                || write.shared_budget_ids.contains(budget_id)
        });
        let Some(budget_id) = existing_budget_id.filter(|_existing| !shared) else {
            create_budget(&mut state, existing, &values);
            return Ok(());
        };
        if !state.budgets.contains_key(&budget_id) {
            create_budget(&mut state, existing, &values);
            return Ok(());
        }
        let Some(row) = state.budgets.get_mut(&budget_id) else {
            return Ok(());
        };
        apply_values(row, &values);
        let keep = meaningful(row);
        if !keep {
            if let Some(index) = existing {
                state.memberships[index].budget = None;
            }
        }
        Ok(())
    }

    async fn find_budget(
        &self,
        budget_id: &str,
    ) -> Result<Option<BudgetLimits>, TeamMemberBudgetError> {
        self.log.record(format!("budget:{budget_id}"));
        Ok(self
            .staged
            .lock()
            .expect("staged")
            .budgets
            .get(budget_id)
            .map(BudgetRow::limits))
    }

    async fn commit(&mut self) -> Result<(), TeamMemberBudgetError> {
        self.log.record("commit".to_owned());
        let staged = std::mem::take(&mut *self.staged.lock().expect("staged"));
        *self.live.lock().expect("state") = staged;
        Ok(())
    }
}

fn create_budget(
    state: &mut MemoryState,
    existing: Option<usize>,
    values: &BTreeMap<String, JsonData>,
) -> Result<(), TeamMemberBudgetError> {
    let Some(index) = existing else {
        return Ok(());
    };
    let source = state.memberships[index]
        .budget
        .as_ref()
        .and_then(|budget_id| state.budgets.get(budget_id).cloned());
    let mut row = source.unwrap_or_else(|| BudgetRow::new(""));
    apply_values(&mut row, values);
    if !meaningful(&row) {
        state.memberships[index].budget = None;
        return;
    }
    let budget_id = format!("created-{}", state.next_id);
    state.next_id = state.next_id.saturating_add(1);
    row.budget_id = budget_id.clone();
    state.budgets.insert(budget_id.clone(), row);
    state.memberships[index].budget = Some(budget_id);
}

fn patch_values(patch: &TeamMemberBudgetPatch) -> BTreeMap<String, JsonData> {
    let supplied = &patch.supplied_fields;
    let mut values = BTreeMap::new();
    insert_field(
        &mut values,
        supplied,
        "max_budget_in_team",
        "max_budget",
        patch.max_budget_in_team.map(amount_value),
    );
    insert_field(
        &mut values,
        supplied,
        "tpm_limit",
        "tpm_limit",
        patch
            .tpm_limit
            .map(|limit| JsonData::Number(Number::from(limit))),
    );
    insert_field(
        &mut values,
        supplied,
        "rpm_limit",
        "rpm_limit",
        patch
            .rpm_limit
            .map(|limit| JsonData::Number(Number::from(limit))),
    );
    insert_field(
        &mut values,
        supplied,
        "budget_duration",
        "budget_duration",
        patch.budget_duration.clone().map(JsonData::String),
    );
    insert_field(
        &mut values,
        supplied,
        "allowed_models",
        "allowed_models",
        patch.allowed_models.as_deref().map(models_value),
    );
    values
}

fn insert_field(
    values: &mut BTreeMap<String, JsonData>,
    supplied: &BTreeSet<String>,
    patch_field: &str,
    column: &str,
    value: Option<JsonData>,
) {
    if value.is_some() || supplied.contains(patch_field) {
        values.insert(column.to_owned(), value.unwrap_or(JsonData::Null));
    }
}

fn models_value(models: &[String]) -> JsonData {
    JsonData::Array(models.iter().cloned().map(JsonData::String).collect())
}

fn amount_value(amount: Amount) -> JsonData {
    let Some(number) = amount.0.to_f64().and_then(Number::from_f64) else {
        return JsonData::Null;
    };
    JsonData::Number(number)
}

fn apply_values(row: &mut BudgetRow, values: &BTreeMap<String, JsonData>) {
    if let Some(value) = values.get("max_budget") {
        row.max_budget = amount_from(value);
    }
    if let Some(value) = values.get("tpm_limit") {
        row.tpm_limit = integer_from(value);
    }
    if let Some(value) = values.get("rpm_limit") {
        row.rpm_limit = integer_from(value);
    }
    if let Some(value) = values.get("budget_duration") {
        row.budget_duration = string_from(value);
    }
    if let Some(value) = values.get("allowed_models") {
        row.allowed_models = strings_from(value);
    }
}

fn amount_from(value: &JsonData) -> Option<Amount> {
    let JsonData::Number(number) = value else {
        return None;
    };
    number.to_string().parse::<Decimal>().ok().map(Amount)
}

fn integer_from(value: &JsonData) -> Option<i64> {
    let JsonData::Number(number) = value else {
        return None;
    };
    number.as_i64()
}

fn string_from(value: &JsonData) -> Option<String> {
    let JsonData::String(text) = value else {
        return None;
    };
    Some(text.clone())
}

fn strings_from(value: &JsonData) -> Vec<String> {
    let JsonData::Array(items) = value else {
        return Vec::new();
    };
    items.iter().filter_map(string_from).collect()
}

fn meaningful(row: &BudgetRow) -> bool {
    row.max_budget.is_some()
        || row.tpm_limit.is_some()
        || row.rpm_limit.is_some()
        || row.budget_duration.is_some()
        || !row.allowed_models.is_empty()
}

fn injected_failure() -> TeamMemberBudgetError {
    TeamMemberBudgetError::Database(MembershipDatabaseError::Decode(serde_json::Error::io(
        std::io::Error::other("injected transaction failure"),
    )))
}
