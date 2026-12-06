use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::membership::{LiteLLMTeamMembership, MembershipBudget};
use betterlite_server_base::key_fields::values::Amount;
use rust_decimal::Decimal;

use super::error::{NOT_A_FLOAT, NOT_FINITE, ResetError};

// The target as the two callers hand it over: the HTTP request model's amount, or the helper's raw
// JSON value, where Python's bool is an int and a bare float can be nonfinite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetTarget {
    Number(Decimal),
    Boolean(bool),
    NonFinite,
}

impl ResetTarget {
    #[must_use]
    pub const fn from_amount(amount: Amount) -> Self {
        Self::Number(amount.0)
    }

    // _validate_team_member_reset_spend_value's isinstance check rejects every non-number, bool kept
    pub fn from_json(value: &JsonValue) -> Result<Self, ResetError> {
        let data = serde_json::from_value::<JsonData>(value.clone()).map_err(|_error| {
            ResetError::BadRequest {
                message: NOT_A_FLOAT.to_owned(),
            }
        })?;
        match data {
            JsonData::Bool(flag) => Ok(Self::Boolean(flag)),
            JsonData::Number(number) => number
                .to_string()
                .parse::<Decimal>()
                .map(Self::Number)
                .map_err(|_error| ResetError::BadRequest {
                    message: NOT_A_FLOAT.to_owned(),
                }),
            JsonData::Null | JsonData::String(_) | JsonData::Array(_) | JsonData::Object(_) => {
                Err(ResetError::BadRequest {
                    message: NOT_A_FLOAT.to_owned(),
                })
            }
        }
    }

    #[must_use]
    pub fn decimal(self) -> Option<Decimal> {
        match self {
            Self::Number(value) => Some(value),
            Self::Boolean(true) => Some(Decimal::ONE),
            Self::Boolean(false) => Some(Decimal::ZERO),
            Self::NonFinite => None,
        }
    }
}

// membership.litellm_budget_table.max_budget if membership.litellm_budget_table else None
#[must_use]
pub fn membership_max_budget(membership: &LiteLLMTeamMembership) -> Option<Decimal> {
    match membership.litellm_budget_table.as_ref()? {
        MembershipBudget::Full(row) => row.budget.max_budget,
        MembershipBudget::Base(row) => row.max_budget,
    }
}

// membership.spend or 0.0
#[must_use]
pub fn membership_spend(membership: &LiteLLMTeamMembership) -> Decimal {
    membership.spend.0.unwrap_or(Decimal::ZERO)
}

// _validate_team_member_reset_spend_value, in the order its checks raise
pub fn validate_reset_spend(
    target: ResetTarget,
    membership: &LiteLLMTeamMembership,
) -> Result<Decimal, ResetError> {
    let Some(reset_to) = target.decimal() else {
        return Err(ResetError::BadRequest {
            message: NOT_FINITE.to_owned(),
        });
    };
    if reset_to < Decimal::ZERO {
        return Err(ResetError::BadRequest {
            message: NOT_FINITE.to_owned(),
        });
    }
    let current_spend = membership_spend(membership);
    if reset_to > current_spend {
        return Err(ResetError::BadRequest {
            message: format!(
                "reset_to ({}) must be <= current spend ({})",
                python_float(reset_to),
                python_float(current_spend)
            ),
        });
    }
    if let Some(max_budget) = membership_max_budget(membership) {
        if reset_to > max_budget {
            return Err(ResetError::BadRequest {
                message: format!(
                    "reset_to ({}) must be <= budget ({})",
                    python_float(reset_to),
                    python_float(max_budget)
                ),
            });
        }
    }
    Ok(reset_to)
}

// str(float): a whole number keeps its ".0", everything else prints its shortest exact form
fn python_float(value: Decimal) -> String {
    let normalized = value.normalize();
    if normalized.scale() == 0 {
        return format!("{normalized}.0");
    }
    normalized.to_string()
}
