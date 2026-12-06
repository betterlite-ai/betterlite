use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::Timestamp;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

// LinkState: one LiteLLM_ModelAccessGroupBudgetTable row, including the columns a response never shows.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LinkState {
    pub access_group_name: String,
    #[serde(default, with = "rust_decimal::serde::float")]
    pub spend: Decimal,
    #[serde(default)]
    pub budget_id: Option<String>,
    #[serde(default)]
    pub created_by: Option<String>,
    #[serde(default)]
    pub updated_by: Option<String>,
}

// the budget columns as a write supplies them, with money in its wire form
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetEffectFields {
    #[serde(default, with = "rust_decimal::serde::float_option")]
    pub max_budget: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::float_option")]
    pub soft_budget: Option<Decimal>,
    #[serde(default)]
    pub budget_duration: Option<String>,
}

// every state-changing call the routes make, in the order they happen
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Effect {
    BudgetCreate {
        budget_id: String,
        created_by: String,
        updated_by: String,
        #[serde(flatten)]
        fields: BudgetEffectFields,
    },
    BudgetUpdate {
        budget_id: String,
        updated_by: String,
        #[serde(flatten)]
        fields: BudgetEffectFields,
        budget_reset_at: Option<String>,
    },
    LinkUpsert {
        access_group_name: String,
        create_budget_id: Option<String>,
        create_created_by: String,
        create_updated_by: String,
        update_budget_id: Option<String>,
        update_updated_by: String,
    },
    LinkDelete {
        access_group_name: String,
    },
    CacheEvict {
        keys: Vec<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BudgetState {
    pub budget_id: String,
    #[serde(with = "rust_decimal::serde::float_option")]
    pub max_budget: Option<Decimal>,
    #[serde(with = "rust_decimal::serde::float_option")]
    pub soft_budget: Option<Decimal>,
    pub budget_duration: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_reset_at: Option<Timestamp>,
}

// the tables after the call: budgets by id, links by access group
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ScriptedState {
    pub budgets: Vec<BudgetState>,
    pub links: Vec<LinkState>,
}

impl ScriptedState {
    #[must_use]
    pub fn from_tables(
        budgets: &BTreeMap<String, crate::model_group_data::types::BudgetRow>,
        links: &BTreeMap<String, LinkState>,
    ) -> Self {
        let budget_states = budgets
            .values()
            .map(|budget| BudgetState {
                budget_id: budget.budget_id.clone(),
                max_budget: budget.max_budget,
                soft_budget: budget.soft_budget,
                budget_duration: budget.budget_duration.clone(),
                budget_reset_at: budget.budget_reset_at,
            })
            .collect();
        Self {
            budgets: budget_states,
            links: links.values().cloned().collect(),
        }
    }
}
