use std::collections::BTreeMap;
use std::sync::Mutex;

use betterlite_db::budget_permission_rows::Timestamp;
use chrono::DateTime;
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::model_group_budget::budget::{BudgetFields, SharedBudgetWrites};
use crate::model_group_budget::errors::BudgetRouteError;
use crate::model_group_budget::testing::cache::lock;
use crate::model_group_budget::testing::effects::{
    BudgetEffectFields, Effect, LinkState, ScriptedState,
};
use crate::model_group_data::errors::GroupDataError;
use crate::model_group_data::ports::{
    BudgetInclude, GroupBudgetCreate, GroupBudgetUpdate, GroupDatabase,
};
use crate::model_group_data::types::{BudgetRow, DeploymentRow, GroupBudgetRow};

// the table writes a test can make fail, each at the call the route reaches
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Failures {
    pub deployment_read: bool,
    pub budget_read: bool,
    pub budget_upsert: bool,
    pub budget_delete: bool,
    pub budget_create: bool,
    pub budget_update: bool,
}

#[derive(Debug, Default)]
struct Tables {
    budgets: BTreeMap<String, BudgetRow>,
    links: BTreeMap<String, LinkState>,
    effects: Vec<Effect>,
}

// the two tables and the deployment tags every budget route reads, all held in memory.
pub struct ScriptedDatabase {
    tables: Mutex<Tables>,
    deployments: Vec<DeploymentRow>,
    failures: Failures,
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

    #[must_use]
    pub fn effects(&self) -> Vec<Effect> {
        let tables = lock(&self.tables);
        tables.effects.clone()
    }

    #[must_use]
    pub fn state(&self) -> ScriptedState {
        let tables = lock(&self.tables);
        ScriptedState::from_tables(&tables.budgets, &tables.links)
    }

    #[must_use]
    pub fn link(&self, access_group: &str) -> Option<LinkState> {
        let tables = lock(&self.tables);
        tables.links.get(access_group).cloned()
    }
}

fn script_failure() -> GroupDataError {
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
        if self.failures.deployment_read {
            return Err(script_failure());
        }
        let found = match model_names {
            None => self.deployments.clone(),
            Some(names) => self
                .deployments
                .iter()
                .filter(|row| names.contains(&row.model_name))
                .cloned()
                .collect(),
        };
        Ok(found)
    }

    async fn deployment_find_unique(
        &self,
        model_id: &str,
    ) -> Result<Option<DeploymentRow>, GroupDataError> {
        if self.failures.deployment_read {
            return Err(script_failure());
        }
        let found = self
            .deployments
            .iter()
            .find(|row| row.model_id == model_id)
            .cloned();
        Ok(found)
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
        if self.failures.budget_read {
            return Err(script_failure());
        }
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
        if self.failures.budget_read {
            return Err(script_failure());
        }
        let tables = lock(&self.tables);
        Ok(tables
            .links
            .values()
            .map(|link| joined(link, &tables.budgets))
            .collect())
    }

    async fn budget_upsert(
        &self,
        create: &GroupBudgetCreate,
        update: &GroupBudgetUpdate,
        _include: BudgetInclude,
    ) -> Result<GroupBudgetRow, GroupDataError> {
        if self.failures.budget_upsert {
            return Err(script_failure());
        }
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
        if self.failures.budget_delete {
            return Err(script_failure());
        }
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

impl SharedBudgetWrites for ScriptedDatabase {
    async fn create_budget(
        &self,
        fields: &BudgetFields,
        actor: &str,
    ) -> Result<String, BudgetRouteError> {
        if self.failures.budget_create {
            return Err(BudgetRouteError::Data(script_failure()));
        }
        let budget_id = "budget-created".to_owned();
        let mut tables = lock(&self.tables);
        let budget = BudgetRow {
            budget_id: budget_id.clone(),
            max_budget: fields.max_budget,
            soft_budget: fields.soft_budget,
            budget_duration: fields.budget_duration.clone(),
            budget_reset_at: None,
        };
        tables.budgets.insert(budget_id.clone(), budget);
        let effect = Effect::BudgetCreate {
            budget_id: budget_id.clone(),
            created_by: actor.to_owned(),
            updated_by: actor.to_owned(),
            fields: BudgetEffectFields {
                max_budget: fields.max_budget,
                soft_budget: fields.soft_budget,
                budget_duration: fields.budget_duration.clone(),
            },
        };
        tables.effects.push(effect);
        Ok(budget_id)
    }

    async fn update_budget(
        &self,
        budget_id: &str,
        fields: &BudgetFields,
        reset_at: Option<&str>,
        actor: &str,
    ) -> Result<(), BudgetRouteError> {
        if self.failures.budget_update {
            return Err(BudgetRouteError::Data(script_failure()));
        }
        let mut tables = lock(&self.tables);
        let Some(budget) = tables.budgets.get_mut(budget_id) else {
            return Err(BudgetRouteError::MissingBudgetRow);
        };
        if let Some(max_budget) = fields.max_budget {
            budget.max_budget = Some(max_budget);
        }
        if let Some(soft_budget) = fields.soft_budget {
            budget.soft_budget = Some(soft_budget);
        }
        if fields.budget_duration.is_some() {
            budget.budget_duration = fields.budget_duration.clone();
        }
        if let Some(reset) = reset_at {
            let parsed = DateTime::parse_from_rfc3339(reset)
                .map_err(|_error| BudgetRouteError::Unrepresentable)?;
            budget.budget_reset_at = Some(Timestamp::Aware(parsed));
        }
        let effect = Effect::BudgetUpdate {
            budget_id: budget_id.to_owned(),
            updated_by: actor.to_owned(),
            fields: BudgetEffectFields {
                max_budget: fields.max_budget,
                soft_budget: fields.soft_budget,
                budget_duration: fields.budget_duration.clone(),
            },
            budget_reset_at: reset_at.map(str::to_owned),
        };
        tables.effects.push(effect);
        Ok(())
    }
}
