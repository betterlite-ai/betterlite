use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::Mutex;

use rust_decimal::Decimal;
use serde::Deserialize;

use crate::model_group_budget::testing::cache::lock;
use crate::model_group_budget::testing::effects::{Effect, LinkState};
use crate::model_group_data::errors::GroupDataError;
use crate::model_group_data::ports::{
    BudgetInclude, GroupBudgetCreate, GroupBudgetUpdate, GroupDatabase,
};
use crate::model_group_data::types::{BudgetRow, DeploymentRow, GroupBudgetRow};

// the table call a test can make fail, each at the call the route reaches
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum FailingCall {
    DeploymentRead,
    BudgetRead,
    BudgetUpsert,
    BudgetDelete,
    BudgetCreate,
    BudgetUpdate,
}

// the calls the route reaches that this case makes raise
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Failures {
    pub calls: BTreeSet<FailingCall>,
}

impl Failures {
    #[must_use]
    pub fn at(calls: &[FailingCall]) -> Self {
        Self {
            calls: calls.iter().copied().collect(),
        }
    }
}

#[derive(Debug, Default)]
pub struct Tables {
    pub budgets: BTreeMap<String, BudgetRow>,
    pub links: BTreeMap<String, LinkState>,
    pub effects: Vec<Effect>,
}

// the two tables and the deployment tags every budget route reads, all held in memory.
pub struct ScriptedDatabase {
    pub tables: Mutex<Tables>,
    pub deployments: Vec<DeploymentRow>,
    pub failures: Failures,
}

impl ScriptedDatabase {
    #[must_use]
    pub fn new(
        deployments: Vec<DeploymentRow>,
        budgets: Vec<BudgetRow>,
        links: Vec<LinkState>,
        failures: Failures,
    ) -> Self {
        let mut tables = Tables::default();
        for budget in budgets {
            tables.budgets.insert(budget.budget_id.clone(), budget);
        }
        for link in links {
            tables.links.insert(link.access_group_name.clone(), link);
        }
        Self {
            tables: Mutex::new(tables),
            deployments,
            failures,
        }
    }

    // the scripted failure of one table call, when the test asked for it
    pub(super) fn check(&self, call: FailingCall) -> Result<(), GroupDataError> {
        if self.failures.calls.contains(&call) {
            return Err(script_failure());
        }
        Ok(())
    }
}

pub(super) fn script_failure() -> GroupDataError {
    GroupDataError::Runtime {
        message: "scripted table failure".to_owned(),
    }
}

fn joined(link: &LinkState, budgets: &BTreeMap<String, BudgetRow>) -> GroupBudgetRow {
    let budget = link
        .budget_id
        .as_ref()
        .and_then(|budget_id| budgets.get(budget_id))
        .cloned();
    GroupBudgetRow {
        access_group_name: link.access_group_name.clone(),
        spend: Some(link.spend),
        budget_id: link.budget_id.clone(),
        litellm_budget_table: budget,
    }
}

impl GroupDatabase for ScriptedDatabase {
    fn deployment_find_many(
        &self,
        model_names: Option<&[String]>,
    ) -> impl Future<Output = Result<Vec<DeploymentRow>, GroupDataError>> + Send {
        if let Err(error) = self.check(FailingCall::DeploymentRead) {
            return ready(Err(error));
        }
        let Some(names) = model_names else {
            return ready(Ok(self.deployments.clone()));
        };
        let mut found = Vec::new();
        for row in &self.deployments {
            if names.contains(&row.model_name) {
                found.push(row.clone());
            }
        }
        ready(Ok(found))
    }

    fn deployment_find_unique(
        &self,
        model_id: &str,
    ) -> impl Future<Output = Result<Option<DeploymentRow>, GroupDataError>> + Send {
        let found = self
            .deployments
            .iter()
            .find(|row| row.model_id == model_id)
            .cloned();
        match self.check(FailingCall::DeploymentRead) {
            Err(error) => ready(Err(error)),
            Ok(()) => ready(Ok(found)),
        }
    }

    fn update_model_info(
        &self,
        _model_id: &str,
        _model_info: &str,
    ) -> impl Future<Output = Result<(), GroupDataError>> + Send {
        ready(Ok(()))
    }

    fn budget_find_unique(
        &self,
        access_group: &str,
        _include: BudgetInclude,
    ) -> impl Future<Output = Result<Option<GroupBudgetRow>, GroupDataError>> + Send {
        if let Err(error) = self.check(FailingCall::BudgetRead) {
            return ready(Err(error));
        }
        let tables = lock(&self.tables);
        ready(Ok(tables
            .links
            .get(access_group)
            .map(|link| joined(link, &tables.budgets))))
    }

    fn budget_find_many(
        &self,
        _include: BudgetInclude,
    ) -> impl Future<Output = Result<Vec<GroupBudgetRow>, GroupDataError>> + Send {
        if let Err(error) = self.check(FailingCall::BudgetRead) {
            return ready(Err(error));
        }
        let tables = lock(&self.tables);
        let mut rows = Vec::with_capacity(tables.links.len());
        for link in tables.links.values() {
            rows.push(joined(link, &tables.budgets));
        }
        drop(tables);
        ready(Ok(rows))
    }

    fn budget_upsert(
        &self,
        create: &GroupBudgetCreate,
        update: &GroupBudgetUpdate,
        _include: BudgetInclude,
    ) -> impl Future<Output = Result<GroupBudgetRow, GroupDataError>> + Send {
        if let Err(error) = self.check(FailingCall::BudgetUpsert) {
            return ready(Err(error));
        }
        let mut tables = lock(&self.tables);
        if let Some(link) = tables.links.get_mut(&create.access_group_name) {
            link.budget_id.clone_from(&update.budget_id);
            link.updated_by = Some(update.updated_by.clone());
        } else {
            let link = LinkState {
                access_group_name: create.access_group_name.clone(),
                spend: Decimal::ZERO,
                budget_id: update.budget_id.clone(),
                created_by: Some(create.created_by.clone()),
                updated_by: Some(create.updated_by.clone()),
            };
            tables.links.insert(create.access_group_name.clone(), link);
        }
        let effect = Effect::LinkUpsert {
            access_group_name: create.access_group_name.clone(),
            create_budget_id: create.budget_id.clone(),
            create_created_by: create.created_by.clone(),
            create_updated_by: create.updated_by.clone(),
            update_budget_id: update.budget_id.clone(),
            update_updated_by: update.updated_by.clone(),
        };
        tables.effects.push(effect);
        let Some(link) = tables.links.get(&create.access_group_name) else {
            return ready(Err(script_failure()));
        };
        ready(Ok(joined(link, &tables.budgets)))
    }

    fn budget_delete(
        &self,
        access_group: &str,
    ) -> impl Future<Output = Result<Option<GroupBudgetRow>, GroupDataError>> + Send {
        if let Err(error) = self.check(FailingCall::BudgetDelete) {
            return ready(Err(error));
        }
        let mut tables = lock(&self.tables);
        let Some(link) = tables.links.remove(access_group) else {
            return ready(Ok(None));
        };
        tables.effects.push(Effect::LinkDelete {
            access_group_name: access_group.to_owned(),
        });
        ready(Ok(Some(joined(&link, &tables.budgets))))
    }
}
