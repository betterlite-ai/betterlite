use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_spend::member_budget_patch::patch::{
    BudgetLimitValue, MemberBudgetPatchSource, PrismaValue, has_meaningful_budget_limit,
    member_budget_patch, prisma_value,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Deserialize)]
#[serde(tag = "function", rename_all = "snake_case")]
pub(crate) enum Input {
    MemberBudgetPatch {
        fields: BTreeMap<String, JsonData>,
    },
    PrismaValue {
        value: PrismaValue,
    },
    IsSetBudgetValue {
        value: PrismaValue,
    },
    HasMeaningfulBudgetLimit {
        values: BTreeMap<String, PrismaValue>,
    },
}

pub(crate) struct Op;

fn invalid(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: "InvalidInput".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}

fn output(value: &impl Serialize) -> HelperResult {
    serde_json::to_value(value).map_err(|error| invalid(error.to_string()))
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            Input::MemberBudgetPatch { fields } => {
                let source = MemberBudgetPatchSource::from_provided(fields)
                    .map_err(|error| invalid(error.to_string()))?;
                output(&member_budget_patch(&source))
            }
            Input::PrismaValue { value } => output(&prisma_value(value.clone())),
            Input::IsSetBudgetValue { value } => Ok(Value::Bool(value.is_set_budget_value())),
            Input::HasMeaningfulBudgetLimit { values } => {
                Ok(json!(has_meaningful_budget_limit(values)))
            }
        }
    }
}
