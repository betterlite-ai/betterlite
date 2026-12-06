use super::{Call, DeploymentInput};
use betterlite_models::decisions::Json;
use betterlite_server_management::model_group_data::errors::GroupDataError;
use betterlite_server_management::model_group_data::ports::{
    BudgetInclude, GroupBudgetCreate, GroupBudgetUpdate, GroupDatabase, ModelAccessGroupCache,
    ModelNameSource,
};
use betterlite_server_management::model_group_data::types::{DeploymentRow, GroupBudgetRow};
use betterlite_server_management::model_group_write::ports::GroupReload;
use betterlite_server_management::model_reload::cache::ReconcileOutcome;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::future::{Future, Ready, ready};
use std::sync::{Arc, Mutex, PoisonError};
pub(super) type Journal = Arc<Mutex<Vec<String>>>;

fn record(journal: &Journal, entry: String) {
    match journal.lock() {
        Ok(mut entries) => entries.push(entry),
        Err(poisoned) => poisoned.into_inner().push(entry),
    }
}

struct FakeState {
    deployments: Vec<DeploymentRow>,
    budget_rows: Vec<GroupBudgetRow>,
    budgets: Vec<String>,
    hidden: BTreeSet<String>,
    reads: usize,
}
pub(super) struct FakeDatabase {
    state: Mutex<FakeState>,
    pub(super) journal: Journal,
}
impl FakeDatabase {
    pub(super) fn from_call(call: &Call) -> Self {
        let deployments = call.deployments.iter().map(DeploymentInput::row).collect();
        let budget_rows = call
            .budget_rows
            .iter()
            .map(|access_group| GroupBudgetRow {
                access_group_name: access_group.clone(),
                spend: None,
                budget_id: None,
                litellm_budget_table: None,
            })
            .collect();
        Self {
            state: Mutex::new(FakeState {
                deployments,
                budget_rows,
                budgets: call.budgets.clone(),
                hidden: call.hide_from_first_read.iter().cloned().collect(),
                reads: 0,
            }),
            journal: Journal::default(),
        }
    }
    fn find_deployment(&self, model_id: &str) -> Option<DeploymentRow> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .deployments
            .iter()
            .find(|row| row.model_id == model_id)
            .cloned()
    }
    pub(super) fn effects(&self) -> Value {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let journal = self.journal.lock().unwrap_or_else(PoisonError::into_inner);
        let deployments: Vec<Value> = state
            .deployments
            .iter()
            .map(|row| {
                json!({
                    "model_id": row.model_id,
                    "model_name": row.model_name,
                    "model_info": row.model_info,
                })
            })
            .collect();
        let budget_groups: Vec<&str> = state
            .budget_rows
            .iter()
            .map(|row| row.access_group_name.as_str())
            .collect();
        json!({
            "deployments": deployments,
            "budget_groups": budget_groups,
            "budgets": state.budgets,
            "operations": journal.clone(),
        })
    }
}
fn never_read<T>() -> Ready<Result<T, GroupDataError>> {
    ready(Err(GroupDataError::Runtime {
        message: "the write handlers never read this table".to_owned(),
    }))
}
impl GroupDatabase for FakeDatabase {
    fn deployment_find_many(
        &self,
        model_names: Option<&[String]>,
    ) -> impl Future<Output = Result<Vec<DeploymentRow>, GroupDataError>> + Send {
        let recorded = model_names.map_or_else(
            || "deployments_read".to_owned(),
            |names| format!("deployments_read_names:{}", names.join(",")),
        );
        record(&self.journal, recorded);
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let rows = match model_names {
            None => {
                state.reads = state.reads.saturating_add(1);
                let hiding = state.reads == 1;
                state
                    .deployments
                    .iter()
                    .filter(|row| !hiding || !state.hidden.contains(&row.model_id))
                    .cloned()
                    .collect()
            }
            Some(names) => state
                .deployments
                .iter()
                .filter(|row| names.contains(&row.model_name))
                .cloned()
                .collect(),
        };
        ready(Ok(rows))
    }
    fn deployment_find_unique(
        &self,
        model_id: &str,
    ) -> impl Future<Output = Result<Option<DeploymentRow>, GroupDataError>> + Send {
        record(&self.journal, format!("deployment_read:{model_id}"));
        ready(Ok(self.find_deployment(model_id)))
    }
    fn update_model_info(
        &self,
        model_id: &str,
        model_info: &str,
    ) -> impl Future<Output = Result<(), GroupDataError>> + Send {
        record(&self.journal, format!("deployment_write:{model_id}"));
        let parsed: Result<Json, GroupDataError> =
            serde_json::from_str(model_info).map_err(GroupDataError::Row);
        let result = parsed.and_then(|value| {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(row) = state
                .deployments
                .iter_mut()
                .find(|row| row.model_id == model_id)
            else {
                return Err(GroupDataError::Runtime {
                    message: format!("deployment {model_id} is not stored"),
                });
            };
            row.model_info = Some(value);
            Ok(())
        });
        ready(result)
    }
    fn budget_find_unique(
        &self,
        _access_group: &str,
        _include: BudgetInclude,
    ) -> impl Future<Output = Result<Option<GroupBudgetRow>, GroupDataError>> + Send {
        never_read()
    }
    fn budget_find_many(
        &self,
        _include: BudgetInclude,
    ) -> impl Future<Output = Result<Vec<GroupBudgetRow>, GroupDataError>> + Send {
        never_read()
    }
    fn budget_upsert(
        &self,
        _create: &GroupBudgetCreate,
        _update: &GroupBudgetUpdate,
        _include: BudgetInclude,
    ) -> impl Future<Output = Result<GroupBudgetRow, GroupDataError>> + Send {
        never_read()
    }
    fn budget_delete(
        &self,
        access_group: &str,
    ) -> impl Future<Output = Result<Option<GroupBudgetRow>, GroupDataError>> + Send {
        record(&self.journal, format!("budget_delete:{access_group}"));
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let position = state
            .budget_rows
            .iter()
            .position(|row| row.access_group_name == access_group);
        let removed = position.map(|index| state.budget_rows.remove(index));
        ready(Ok(removed))
    }
}
pub(super) struct FakeCache {
    pub(super) journal: Journal,
}
impl ModelAccessGroupCache for FakeCache {
    fn evict_group_cache_keys(&self, cache_keys: &[String]) -> impl Future<Output = ()> + Send {
        for key in cache_keys {
            record(&self.journal, format!("evict:{key}"));
        }
        ready(())
    }
}
pub(super) struct RouterNames(pub(super) Vec<String>);
impl ModelNameSource for RouterNames {
    fn model_names(&self) -> Result<Option<Vec<String>>, GroupDataError> {
        Ok(Some(self.0.clone()))
    }
}
pub(super) struct FakeReload {
    pub(super) journal: Journal,
    pub(super) router_present: bool,
    pub(super) database_present: bool,
    pub(super) before: BTreeSet<String>,
    pub(super) outcome: ReconcileOutcome,
}
impl FakeReload {
    pub(super) fn from_call(call: &Call, journal: Journal) -> Self {
        Self {
            journal,
            router_present: call.router_model_names.is_some(),
            database_present: call.database,
            before: call.live_before.iter().cloned().collect(),
            outcome: ReconcileOutcome {
                still_desired: call
                    .reload_still_desired
                    .as_ref()
                    .map(|ids| ids.iter().cloned().collect()),
                live_after: call
                    .reload_live_after
                    .as_ref()
                    .map(|ids| ids.iter().cloned().collect()),
            },
        }
    }
}

impl GroupReload for FakeReload {
    fn live_model_ids(&self) -> BTreeSet<String> {
        if self.router_present {
            record(&self.journal, "snapshot".to_owned());
        }
        self.before.clone()
    }
    fn clear_cache(&self) -> impl Future<Output = ReconcileOutcome> + Send {
        if self.router_present && self.database_present {
            record(&self.journal, "clear_cache".to_owned());
            return ready(self.outcome.clone());
        }
        ready(ReconcileOutcome::default())
    }
}
