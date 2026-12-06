use std::str::FromStr as _;

use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde_json::Number;

use crate::model_group_budget::budget::BudgetFields;
use crate::model_group_budget::errors::{BudgetRouteError, ValidationBody, ValidationIssue};

const FIELDS: [&str; 4] = ["budget_id", "max_budget", "soft_budget", "budget_duration"];
const BODY_LOC: &str = "body";
const MODEL_ATTRIBUTES_MESSAGE: &str =
    "Input should be a valid dictionary or object to extract fields from";
const EXTRA_MESSAGE: &str = "Extra inputs are not permitted";
const STRING_MESSAGE: &str = "Input should be a valid string";
const NUMBER_MESSAGE: &str = "Input should be a valid number";
const GREATER_THAN_OR_EQUAL_MESSAGE: &str = "Input should be greater than or equal to 0";
const REQUIRED_MESSAGE: &str = "Field required";
const JSON_DECODE_MESSAGE: &str = "JSON decode error";

// AccessGroupBudgetRequest: every field defaults to null and unknown keys are rejected.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccessGroupBudgetRequest {
    pub budget_id: Option<String>,
    pub max_budget: Option<Decimal>,
    pub soft_budget: Option<Decimal>,
    pub budget_duration: Option<String>,
}

impl AccessGroupBudgetRequest {
    // model_dump(exclude_none=True) is empty exactly when every field is absent or null
    #[must_use]
    pub fn is_empty(&self) -> bool {
        let no_id = self.budget_id.is_none();
        let no_money = self.max_budget.is_none() && self.soft_budget.is_none();
        no_id && no_money && self.budget_duration.is_none()
    }

    #[must_use]
    pub fn fields(&self) -> BudgetFields {
        let max_budget = self.max_budget;
        let soft_budget = self.soft_budget;
        BudgetFields {
            max_budget,
            soft_budget,
            budget_duration: self.budget_duration.clone(),
        }
    }
}

// FastAPI answers an absent body with 422 missing at ["body"]; a null or any other non-object body is model_attributes_type.
pub fn decode_access_group_budget(
    bytes: &[u8],
) -> Result<AccessGroupBudgetRequest, BudgetRouteError> {
    if bytes.is_empty() {
        return Err(BudgetRouteError::Validation(ValidationBody {
            detail: vec![ValidationIssue {
                kind: "missing",
                loc: vec![BODY_LOC.to_owned()],
                msg: REQUIRED_MESSAGE,
            }],
        }));
    }
    let value: Json = match serde_json::from_slice(bytes) {
        Ok(value) => value,
        Err(_error) => {
            return Err(BudgetRouteError::Validation(ValidationBody {
                detail: vec![ValidationIssue {
                    kind: "json_invalid",
                    loc: vec![BODY_LOC.to_owned()],
                    msg: JSON_DECODE_MESSAGE,
                }],
            }));
        }
    };
    let Json::Object(object) = value else {
        return Err(BudgetRouteError::Validation(ValidationBody {
            detail: vec![ValidationIssue {
                kind: "model_attributes_type",
                loc: vec![BODY_LOC.to_owned()],
                msg: MODEL_ATTRIBUTES_MESSAGE,
            }],
        }));
    };
    decode_object(&object)
}

fn decode_object(
    object: &IndexMap<String, Json>,
) -> Result<AccessGroupBudgetRequest, BudgetRouteError> {
    let mut issues = Vec::new();
    let budget_id = match object.get("budget_id") {
        Some(value) => text_field(value, "budget_id", &mut issues),
        None => None,
    };
    let max_budget = match object.get("max_budget") {
        Some(value) => money_field(value, "max_budget", &mut issues),
        None => None,
    };
    let soft_budget = match object.get("soft_budget") {
        Some(value) => money_field(value, "soft_budget", &mut issues),
        None => None,
    };
    let budget_duration = match object.get("budget_duration") {
        Some(value) => text_field(value, "budget_duration", &mut issues),
        None => None,
    };
    for key in object.keys() {
        if !FIELDS.contains(&key.as_str()) {
            issues.push(ValidationIssue {
                kind: "extra_forbidden",
                loc: vec![BODY_LOC.to_owned(), key.clone()],
                msg: EXTRA_MESSAGE,
            });
        }
    }
    if !issues.is_empty() {
        return Err(BudgetRouteError::Validation(ValidationBody {
            detail: issues,
        }));
    }
    Ok(AccessGroupBudgetRequest {
        budget_id,
        max_budget,
        soft_budget,
        budget_duration,
    })
}

// pydantic validates fields in declaration order and reports each supplied field once
fn text_field(value: &Json, field: &str, issues: &mut Vec<ValidationIssue>) -> Option<String> {
    match value {
        Json::Null => None,
        Json::Text(text) => Some(text.clone()),
        Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            issues.push(ValidationIssue {
                kind: "string_type",
                loc: vec![BODY_LOC.to_owned(), field.to_owned()],
                msg: STRING_MESSAGE,
            });
            None
        }
    }
}

// Field(default=None, ge=0): a parsed number below zero is greater_than_equal, never a stored value.
fn money_field(value: &Json, field: &str, issues: &mut Vec<ValidationIssue>) -> Option<Decimal> {
    let number = match value {
        Json::Null => return None,
        Json::Number(number) => number,
        Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => {
            issues.push(ValidationIssue {
                kind: "float_type",
                loc: vec![BODY_LOC.to_owned(), field.to_owned()],
                msg: NUMBER_MESSAGE,
            });
            return None;
        }
    };
    let Some(parsed) = decimal_of(number) else {
        issues.push(ValidationIssue {
            kind: "float_type",
            loc: vec![BODY_LOC.to_owned(), field.to_owned()],
            msg: NUMBER_MESSAGE,
        });
        return None;
    };
    if parsed < Decimal::ZERO {
        issues.push(ValidationIssue {
            kind: "greater_than_equal",
            loc: vec![BODY_LOC.to_owned(), field.to_owned()],
            msg: GREATER_THAN_OR_EQUAL_MESSAGE,
        });
        return None;
    }
    Some(parsed)
}

// the JSON text keeps a budget's exact decimal value; an exponent falls back to the float form
fn decimal_of(number: &Number) -> Option<Decimal> {
    let text = number.to_string();
    match Decimal::from_str(&text) {
        Ok(value) => Some(value),
        Err(_error) => number.as_f64().and_then(Decimal::from_f64_retain),
    }
}
