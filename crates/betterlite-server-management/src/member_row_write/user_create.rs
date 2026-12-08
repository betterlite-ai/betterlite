use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::table::TokenValue;
use betterlite_db::key_user_writes::columns::{UserColumn, UserWrite};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use tokio_postgres::types::ToSql;

use crate::member_row_write::error::MemberRowWriteError;

pub(super) struct UserParam {
    pub(super) value: Box<dyn ToSql + Send + Sync>,
    pub(super) json: bool,
}

impl UserParam {
    // jsonify_object leaves a text value, so a JSON column's marker casts the text back to jsonb
    fn placeholder(&self, index: usize) -> String {
        if self.json {
            return format!("${index}::text::jsonb");
        }
        format!("${index}")
    }
}

// the INSERT the transaction path runs: only the columns the create map names, so the table's defaults still apply.
pub(super) struct UserInsert {
    pub(super) columns: Vec<&'static str>,
    pub(super) parameters: Vec<UserParam>,
}

impl UserInsert {
    #[must_use]
    pub(super) fn placeholders(&self) -> Vec<String> {
        self.parameters
            .iter()
            .enumerate()
            .map(|(offset, parameter)| parameter.placeholder(offset.saturating_add(1)))
            .collect()
    }
}

pub(super) fn user_insert(
    data: &BTreeMap<String, JsonData>,
) -> Result<UserInsert, MemberRowWriteError> {
    let mut columns = Vec::with_capacity(data.len());
    let mut parameters = Vec::with_capacity(data.len());
    for (name, value) in data {
        let target = column(name).ok_or_else(|| invalid(name))?;
        columns.push(target.field.definition().name);
        parameters.push((target.parameter)(name, value)?);
    }
    Ok(UserInsert {
        columns,
        parameters,
    })
}

// B2362's insert_data takes the same create map as typed columns instead of a JSON payload.
pub(super) fn user_write(
    data: &BTreeMap<String, JsonData>,
) -> Result<UserWrite, MemberRowWriteError> {
    data.iter()
        .map(|(name, value)| {
            let target = column(name).ok_or_else(|| invalid(name))?;
            // a JSON column keeps its value as it came, so it names no typed token
            let token = target.token.map_or_else(
                || Ok(TokenValue::Json(value.clone())),
                |convert| convert(name, value),
            )?;
            Ok((target.field, token))
        })
        .collect::<Result<BTreeMap<_, _>, MemberRowWriteError>>()
        .map(UserWrite)
}

type ParameterFn = fn(&str, &JsonData) -> Result<UserParam, MemberRowWriteError>;
type TokenFn = fn(&str, &JsonData) -> Result<TokenValue, MemberRowWriteError>;

// a create key: the user table column it names and the two ways the write paths bind it
struct Column {
    field: UserColumn,
    parameter: ParameterFn,
    token: Option<TokenFn>,
}

impl Column {
    const fn text(field: UserColumn) -> Self {
        Self {
            field,
            parameter: text_parameter,
            token: Some(text_token),
        }
    }

    const fn array(field: UserColumn) -> Self {
        Self {
            field,
            parameter: array_parameter,
            token: Some(array_token),
        }
    }

    const fn money(field: UserColumn) -> Self {
        Self {
            field,
            parameter: money_parameter,
            token: Some(money_token),
        }
    }

    const fn json(field: UserColumn) -> Self {
        Self {
            field,
            parameter: json_parameter,
            token: None,
        }
    }
}

// the create keys get_new_internal_user_defaults, its teams assignment and a jsonified create can produce
fn column(name: &str) -> Option<Column> {
    Some(match name {
        "user_id" => Column::text(UserColumn::UserId),
        "user_email" => Column::text(UserColumn::UserEmail),
        "user_role" => Column::text(UserColumn::UserRole),
        "budget_duration" => Column::text(UserColumn::BudgetDuration),
        "models" => Column::array(UserColumn::Models),
        "teams" => Column::array(UserColumn::Teams),
        "max_budget" => Column::money(UserColumn::MaxBudget),
        "metadata" => Column::json(UserColumn::Metadata),
        "model_spend" => Column::json(UserColumn::ModelSpend),
        "model_max_budget" => Column::json(UserColumn::ModelMaxBudget),
        _ => return None,
    })
}

// a null create value is the column's SQL NULL, never a value a typed column accepts
const fn nullable(value: &JsonData) -> Option<&JsonData> {
    if matches!(value, JsonData::Null) {
        return None;
    }
    Some(value)
}

fn text_parameter(name: &str, value: &JsonData) -> Result<UserParam, MemberRowWriteError> {
    let Some(present) = nullable(value) else {
        return Ok(UserParam {
            value: Box::new(Option::<String>::None),
            json: false,
        });
    };
    Ok(UserParam {
        value: Box::new(Some(text_value(name, present)?)),
        json: false,
    })
}

fn text_token(name: &str, value: &JsonData) -> Result<TokenValue, MemberRowWriteError> {
    let Some(present) = nullable(value) else {
        return Ok(TokenValue::Null);
    };
    Ok(TokenValue::Text(text_value(name, present)?))
}

fn array_parameter(name: &str, value: &JsonData) -> Result<UserParam, MemberRowWriteError> {
    let Some(present) = nullable(value) else {
        return Ok(UserParam {
            value: Box::new(Option::<Vec<String>>::None),
            json: false,
        });
    };
    Ok(UserParam {
        value: Box::new(Some(array_value(name, present)?)),
        json: false,
    })
}

fn array_token(name: &str, value: &JsonData) -> Result<TokenValue, MemberRowWriteError> {
    let Some(present) = nullable(value) else {
        return Ok(TokenValue::Null);
    };
    Ok(TokenValue::TextArray(array_value(name, present)?))
}

fn money_parameter(name: &str, value: &JsonData) -> Result<UserParam, MemberRowWriteError> {
    let Some(present) = nullable(value) else {
        return Ok(UserParam {
            value: Box::new(Option::<f64>::None),
            json: false,
        });
    };
    let amount = money_value(name, present)?;
    Ok(UserParam {
        value: Box::new(Some(money_float(amount, name)?)),
        json: false,
    })
}

fn money_token(name: &str, value: &JsonData) -> Result<TokenValue, MemberRowWriteError> {
    let Some(present) = nullable(value) else {
        return Ok(TokenValue::Null);
    };
    Ok(TokenValue::Number(money_value(name, present)?))
}

fn json_parameter(name: &str, value: &JsonData) -> Result<UserParam, MemberRowWriteError> {
    let Some(present) = nullable(value) else {
        return Ok(UserParam {
            value: Box::new(Option::<String>::None),
            json: true,
        });
    };
    Ok(UserParam {
        value: Box::new(Some(text_value(name, present)?)),
        json: true,
    })
}

fn text_value(name: &str, value: &JsonData) -> Result<String, MemberRowWriteError> {
    let JsonData::String(text) = value else {
        return Err(invalid(name));
    };
    Ok(text.clone())
}

fn array_value(name: &str, value: &JsonData) -> Result<Vec<String>, MemberRowWriteError> {
    let JsonData::Array(items) = value else {
        return Err(invalid(name));
    };
    items.iter().map(|item| string_item(item, name)).collect()
}

fn string_item(item: &JsonData, name: &str) -> Result<String, MemberRowWriteError> {
    let JsonData::String(text) = item else {
        return Err(invalid(name));
    };
    Ok(text.clone())
}

fn money_value(name: &str, value: &JsonData) -> Result<Decimal, MemberRowWriteError> {
    let JsonData::Number(number) = value else {
        return Err(invalid(name));
    };
    decimal_text(&number.to_string()).ok_or_else(|| invalid(name))
}

fn money_float(amount: Decimal, name: &str) -> Result<f64, MemberRowWriteError> {
    amount
        .to_f64()
        .filter(|candidate| candidate.is_finite())
        .ok_or_else(|| invalid(name))
}

fn decimal_text(text: &str) -> Option<Decimal> {
    text.parse::<Decimal>()
        .ok()
        .or_else(|| Decimal::from_scientific(text).ok())
}

fn invalid(name: &str) -> MemberRowWriteError {
    MemberRowWriteError::Column {
        field: name.to_owned(),
    }
}
