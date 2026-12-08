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

// a create key: the user table column it names, the shape the transaction path binds it in and the repository path's token
#[derive(Clone, Copy)]
struct Column {
    key: &'static str,
    field: UserColumn,
    kind: ColumnKind,
    token: Option<TokenFn>,
}

type TokenFn = fn(&str, &JsonData) -> Result<TokenValue, MemberRowWriteError>;

// how a create value reaches its column: text, text[], double precision or jsonb
#[derive(Clone, Copy)]
enum ColumnKind {
    Text,
    Array,
    Money,
    Json,
}

// the create keys get_new_internal_user_defaults, its teams assignment and a jsonified create can produce
const COLUMNS: [Column; 10] = [
    Column {
        key: "user_id",
        field: UserColumn::UserId,
        kind: ColumnKind::Text,
        token: Some(text_token),
    },
    Column {
        key: "user_email",
        field: UserColumn::UserEmail,
        kind: ColumnKind::Text,
        token: Some(text_token),
    },
    Column {
        key: "user_role",
        field: UserColumn::UserRole,
        kind: ColumnKind::Text,
        token: Some(text_token),
    },
    Column {
        key: "budget_duration",
        field: UserColumn::BudgetDuration,
        kind: ColumnKind::Text,
        token: Some(text_token),
    },
    Column {
        key: "models",
        field: UserColumn::Models,
        kind: ColumnKind::Array,
        token: Some(array_token),
    },
    Column {
        key: "teams",
        field: UserColumn::Teams,
        kind: ColumnKind::Array,
        token: Some(array_token),
    },
    Column {
        key: "max_budget",
        field: UserColumn::MaxBudget,
        kind: ColumnKind::Money,
        token: Some(money_token),
    },
    Column {
        key: "metadata",
        field: UserColumn::Metadata,
        kind: ColumnKind::Json,
        token: None,
    },
    Column {
        key: "model_spend",
        field: UserColumn::ModelSpend,
        kind: ColumnKind::Json,
        token: None,
    },
    Column {
        key: "model_max_budget",
        field: UserColumn::ModelMaxBudget,
        kind: ColumnKind::Json,
        token: None,
    },
];

fn user_column(name: &str) -> Result<Column, MemberRowWriteError> {
    let Some(entry) = COLUMNS.iter().find(|candidate| candidate.key == name) else {
        return Err(invalid(name));
    };
    Ok(*entry)
}

pub(super) fn user_insert(
    data: &BTreeMap<String, JsonData>,
) -> Result<UserInsert, MemberRowWriteError> {
    let mut columns = Vec::with_capacity(data.len());
    let mut parameters = Vec::with_capacity(data.len());
    for (name, value) in data {
        let target = user_column(name)?;
        columns.push(target.field.definition().name);
        parameters.push(parameter(target.kind, name, value)?);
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
            let target = user_column(name)?;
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

// a null create value is the column's SQL NULL, never a value a typed column accepts
const fn nullable(value: &JsonData) -> Option<&JsonData> {
    if matches!(value, JsonData::Null) {
        return None;
    }
    Some(value)
}

// the caller-transaction path binds a typed value, and a JSON column's marker casts the text back to jsonb
fn parameter(
    kind: ColumnKind,
    name: &str,
    value: &JsonData,
) -> Result<UserParam, MemberRowWriteError> {
    let sql_value: Box<dyn ToSql + Send + Sync> = match (kind, nullable(value)) {
        (ColumnKind::Text | ColumnKind::Json, None) => Box::new(Option::<String>::None),
        (ColumnKind::Array, None) => Box::new(Option::<Vec<String>>::None),
        (ColumnKind::Money, None) => Box::new(Option::<f64>::None),
        (ColumnKind::Text | ColumnKind::Json, Some(present)) => {
            Box::new(Some(text_value(name, present)?))
        }
        (ColumnKind::Array, Some(present)) => Box::new(Some(array_value(name, present)?)),
        (ColumnKind::Money, Some(present)) => {
            Box::new(Some(money_float(money_value(name, present)?, name)?))
        }
    };
    Ok(UserParam {
        value: sql_value,
        json: matches!(kind, ColumnKind::Json),
    })
}

fn text_token(name: &str, value: &JsonData) -> Result<TokenValue, MemberRowWriteError> {
    let Some(present) = nullable(value) else {
        return Ok(TokenValue::Null);
    };
    Ok(TokenValue::Text(text_value(name, present)?))
}

fn array_token(name: &str, value: &JsonData) -> Result<TokenValue, MemberRowWriteError> {
    let Some(present) = nullable(value) else {
        return Ok(TokenValue::Null);
    };
    Ok(TokenValue::TextArray(array_value(name, present)?))
}

fn money_token(name: &str, value: &JsonData) -> Result<TokenValue, MemberRowWriteError> {
    let Some(present) = nullable(value) else {
        return Ok(TokenValue::Null);
    };
    Ok(TokenValue::Number(money_value(name, present)?))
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
