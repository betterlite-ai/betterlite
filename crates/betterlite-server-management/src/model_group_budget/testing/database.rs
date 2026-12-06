use std::collections::{BTreeMap, BTreeSet};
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
    deployments: Vec<DeploymentRow>,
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
    async fn deployment_find_many(
        &self,
        model_names: Option<&[String]>,
    ) -> Result<Vec<DeploymentRow>, GroupDataError> {
        self.check(FailingCall::DeploymentRead)?;
        let Some(names) = model_names else {
            return Ok(self.deployments.clone());
        };
        let mut found = Vec::new();
        for row in &self.deployments {
            if names.contains(&row.model_name) {
                found.push(row.clone());
            }
        }
        Ok(found)
    }

    async fn deployment_find_unique(
        &self,
        model_id: &str,
    ) -> Result<Option<DeploymentRow>, GroupDataError> {
        self.check(FailingCall::DeploymentRead)?;
        Ok(self
            .deployments
            .iter()
            .find(|row| row.model_id == model_id)
            .cloned())
    }

    async fn update_model_info(
        &self,
        _model_id: &str,
        _model_info: &str,
    ) -> Result<(), GroupDataError> {
        Ok(())
    }

    async fn budget_find_unique(
        &self,
        access_group: &str,
        _include: BudgetInclude,
    ) -> Result<Option<GroupBudgetRow>, GroupDataError> {
        self.check(FailingCall::BudgetRead)?;
        let tables = lock(&self.tables);
        Ok(tables
            .links
            .get(access_group)
            .map(|link| joined(link, &tables.budgets)))
    }

    async fn budget_find_many(
        &self,
        _include: BudgetInclude,
    ) -> Result<Vec<GroupBudgetRow>, GroupDataError> {
        self.check(FailingCall::BudgetRead)?;
        let tables = lock(&self.tables);
        let mut rows = Vec::with_capacity(tables.links.len());
        for link in tables.links.values() {
            rows.push(joined(link, &tables.budgets));
        }
        Ok(rows)
    }

    async fn budget_upsert(
        &self,
        create: &GroupBudgetCreate,
        update: &GroupBudgetUpdate,
        _include: BudgetInclude,
    ) -> Result<GroupBudgetRow, GroupDataError> {
        self.check(FailingCall::BudgetUpsert)?;
        let mut tables = lock(&self.tables);
        match tables.links.get_mut(&create.access_group_name) {
            Some(link) => {
                link.budget_id = update.budget_id.clone();
                link.updated_by = Some(update.updated_by.clone());
            }
            None => {
                let link = LinkState {
                    access_group_name: create.access_group_name.clone(),
                    spend: Decimal::ZERO,
                    budget_id: update.budget_id.clone(),
                    created_by: Some(create.created_by.clone()),
                    updated_by: Some(create.updated_by.clone()),
                };
                tables.links.insert(create.access_group_name.clone(), link);
            }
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
        let link = tables
            .links
            .get(&create.access_group_name)
            .ok_or_else(script_failure)?;
        Ok(joined(link, &tables.budgets))
    }

    async fn budget_delete(
        &self,
        access_group: &str,
    ) -> Result<Option<GroupBudgetRow>, GroupDataError> {
        self.check(FailingCall::BudgetDelete)?;
        let mut tables = lock(&self.tables);
        let Some(link) = tables.links.remove(access_group) else {
            return Ok(None);
        };
        tables.effects.push(Effect::LinkDelete {
            access_group_name: access_group.to_owned(),
        });
        Ok(Some(joined(&link, &tables.budgets)))
    }
}
