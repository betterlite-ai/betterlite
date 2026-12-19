use std::future::{Future, ready};

use betterlite_db::budget_permission_rows::Timestamp;
use chrono::DateTime;

use crate::model_group_budget::budget::{BudgetFields, SharedBudgetWrites};
use crate::model_group_budget::errors::BudgetRouteError;
use crate::model_group_budget::testing::cache::lock;
use crate::model_group_budget::testing::database::{FailingCall, ScriptedDatabase};
use crate::model_group_budget::testing::effects::{BudgetEffectFields, Effect};
use crate::model_group_data::types::BudgetRow;

impl SharedBudgetWrites for ScriptedDatabase {
    fn create_budget(
        &self,
        fields: &BudgetFields,
        actor: &str,
    ) -> impl Future<Output = Result<String, BudgetRouteError>> + Send {
        if let Err(error) = self.check(FailingCall::BudgetCreate) {
            return ready(Err(BudgetRouteError::from(error)));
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
        drop(tables);
        ready(Ok(budget_id))
    }

    fn update_budget(
        &self,
        budget_id: &str,
        fields: &BudgetFields,
        reset_at: Option<&str>,
        actor: &str,
    ) -> impl Future<Output = Result<(), BudgetRouteError>> + Send {
        if let Err(error) = self.check(FailingCall::BudgetUpdate) {
            return ready(Err(BudgetRouteError::from(error)));
        }
        let mut tables = lock(&self.tables);
        let Some(budget) = tables.budgets.get_mut(budget_id) else {
            return ready(Err(BudgetRouteError::MissingBudgetRow));
        };
        if let Some(max_budget) = fields.max_budget {
            budget.max_budget = Some(max_budget);
        }
        if let Some(soft_budget) = fields.soft_budget {
            budget.soft_budget = Some(soft_budget);
        }
        if fields.budget_duration.is_some() {
            budget.budget_duration.clone_from(&fields.budget_duration);
        }
        if let Some(reset) = reset_at {
            let Ok(parsed) = DateTime::parse_from_rfc3339(reset) else {
                return ready(Err(BudgetRouteError::Unrepresentable));
            };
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
        drop(tables);
        ready(Ok(()))
    }
}
