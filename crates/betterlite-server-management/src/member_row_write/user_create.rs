use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::table::TokenValue;
use betterlite_db::key_user_writes::columns::{UserColumn, UserWrite};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use tokio_postgres::types::ToSql;

use crate::member_row_write::error::MemberRowWriteError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldKind {
    Text,
    Array,
    Money,
    Json,
}

// the create keys get_new_internal_user_defaults, its teams assignment and a jsonified create can produce
fn column(name: &str) -> Option<(UserColumn, FieldKind)> {
    Some(match name {
        "user_id" => (UserColumn::UserId, FieldKind::Text),
        "user_email" => (UserColumn::UserEmail, FieldKind::Text),
        "user_role" => (UserColumn::UserRole, FieldKind::Text),
        "budget_duration" => (UserColumn::BudgetDuration, FieldKind::Text),
        "models" => (UserColumn::Models, FieldKind::Array),
        "teams" => (UserColumn::Teams, FieldKind::Array),
        "max_budget" => (UserColumn::MaxBudget, FieldKind::Money),
        "metadata" => (UserColumn::Metadata, FieldKind::Json),
        "model_spend" => (UserColumn::ModelSpend, FieldKind::Json),
        "model_max_budget" => (UserColumn::ModelMaxBudget, FieldKind::Json),
        _ => return None,
    })
}

pub(super) enum UserParam {
    Text(Option<String>),
    Array(Option<Vec<String>>),
    Money(Option<f64>),
    Json(Option<String>),
}

impl UserParam {
    pub(super) fn bind(&self) -> &(dyn ToSql + Sync) {
        match self {
            Self::Text(value) => value,
            Self::Array(value) => value,
            Self::Money(value) => value,
            Self::Json(value) => value,
        }
    }

    // jsonify_object leaves a text value, so a JSON column's marker casts the text back to jsonb
    fn placeholder(&self, index: usize) -> String {
        match self {
            Self::Text(_) | Self::Array(_) | Self::Money(_) => format!("${index}"),
            Self::Json(_) => format!("${index}::text::jsonb"),
        }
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
        let (field, kind) = column(name).ok_or_else(|| invalid(name))?;
        columns.push(field.definition().name);
        parameters.push(parameter(kind, name, value)?);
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
    let mut fields = BTreeMap::new();
    for (name, value) in data {
        let (field, kind) = column(name).ok_or_else(|| invalid(name))?;
        fields.insert(field, token(kind, name, value)?);
    }
    Ok(UserWrite(fields))
}

fn parameter(
    kind: FieldKind,
    name: &str,
    value: &JsonData,
) -> Result<UserParam, MemberRowWriteError> {
    match kind {
        FieldKind::Text => text_value(name, value).map(UserParam::Text),
        FieldKind::Array => array_value(name, value).map(UserParam::Array),
        FieldKind::Money => {
            let amount = money_value(name, value)?;
            let float = amount
                .map(|amount| {
                    amount
                        .to_f64()
                        .filter(|candidate| candidate.is_finite())
                        .ok_or_else(|| invalid(name))
                })
                .transpose()?;
            Ok(UserParam::Money(float))
        }
        FieldKind::Json => json_value(name, value).map(UserParam::Json),
    }
}

fn token(kind: FieldKind, name: &str, value: &JsonData) -> Result<TokenValue, MemberRowWriteError> {
    match kind {
        FieldKind::Text => Ok(text_value(name, value)?.map_or(TokenValue::Null, TokenValue::Text)),
        FieldKind::Array => {
            Ok(array_value(name, value)?.map_or(TokenValue::Null, TokenValue::TextArray))
        }
        FieldKind::Money => {
            Ok(money_value(name, value)?.map_or(TokenValue::Null, TokenValue::Number))
        }
        FieldKind::Json => Ok(TokenValue::Json(value.clone())),
    }
}

fn text_value(name: &str, value: &JsonData) -> Result<Option<String>, MemberRowWriteError> {
    match value {
        JsonData::Null => Ok(None),
        JsonData::String(text) => Ok(Some(text.clone())),
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::Array(_) | JsonData::Object(_) => {
            Err(invalid(name))
        }
    }
}

fn array_value(name: &str, value: &JsonData) -> Result<Option<Vec<String>>, MemberRowWriteError> {
    match value {
        JsonData::Null => Ok(None),
        JsonData::Array(items) => Ok(Some(array_entries(name, items)?)),
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::String(_) | JsonData::Object(_) => {
            Err(invalid(name))
        }
    }
}

fn array_entries(name: &str, items: &[JsonData]) -> Result<Vec<String>, MemberRowWriteError> {
    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        let JsonData::String(text) = item else {
            return Err(invalid(name));
        };
        entries.push(text.clone());
    }
    Ok(entries)
}

fn money_value(name: &str, value: &JsonData) -> Result<Option<Decimal>, MemberRowWriteError> {
    match value {
        JsonData::Null => Ok(None),
        JsonData::Number(number) => decimal_text(&number.to_string())
            .map(Some)
            .ok_or_else(|| invalid(name)),
        JsonData::Bool(_) | JsonData::String(_) | JsonData::Array(_) | JsonData::Object(_) => {
            Err(invalid(name))
        }
    }
}

// _create_user_row runs jsonify_object first, so a JSON column holds the dumped text and nothing else
fn json_value(name: &str, value: &JsonData) -> Result<Option<String>, MemberRowWriteError> {
    match value {
        JsonData::Null => Ok(None),
        JsonData::String(text) => Ok(Some(text.clone())),
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::Array(_) | JsonData::Object(_) => {
            Err(invalid(name))
        }
    }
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
