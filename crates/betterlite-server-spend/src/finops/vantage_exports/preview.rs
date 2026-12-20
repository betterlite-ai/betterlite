use betterlite_db::finops::focus::UsageData;
use betterlite_logging::finops::focus::engine::rows;
use betterlite_logging::finops::focus::engine::summary::{count_unique, sum_column};
use betterlite_logging::focus_records::table::{ColumnValues, FocusTable};
use betterlite_logging::focus_records::transformer::transform;
use betterlite_models::decisions::Json;
use betterlite_models::vantage_endpoints::VantageExportResponse;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde_json::Number;

use super::VantageExportError;

const SAMPLE_SIZE: usize = 50;

pub(super) fn response(mut data: UsageData) -> Result<VantageExportResponse, VantageExportError> {
    let normalized = transform(&rows::decode(&data)?)?;
    let summary = totals(&data, normalized.rows)?;
    data.truncate(SAMPLE_SIZE);
    let usage = serde_json::from_slice(&serde_json::to_vec(&data)?)?;
    let sample = (0..normalized.rows)
        .take(SAMPLE_SIZE)
        .map(|index| row(&normalized, index))
        .collect::<Result<Vec<_>, _>>()?;
    let result = Json::Object(IndexMap::from([
        ("usage_data".to_owned(), usage),
        ("normalized_data".to_owned(), Json::List(sample)),
        ("summary".to_owned(), summary.clone()),
    ]));
    Ok(VantageExportResponse {
        message: "Vantage dry run export completed successfully.".to_owned(),
        status: "success".to_owned(),
        dry_run_data: Some(result),
        summary: Some(summary),
    })
}

fn totals(data: &UsageData, count: usize) -> Result<Json, VantageExportError> {
    Ok(Json::Object(IndexMap::from([
        (
            "total_records".to_owned(),
            Json::Number(Number::from(count)),
        ),
        (
            "total_spend".to_owned(),
            decimal(sum_column(data, "spend")?)?,
        ),
        (
            "total_tokens".to_owned(),
            decimal(sum_column(data, "total_tokens")?)?,
        ),
        (
            "unique_teams".to_owned(),
            Json::Number(Number::from(count_unique(data, "team_id"))),
        ),
        (
            "unique_models".to_owned(),
            Json::Number(Number::from(count_unique(data, "model"))),
        ),
    ])))
}

fn decimal(value: Decimal) -> Result<Json, serde_json::Error> {
    // Keep the decimal point on whole amounts and quantities without rounding through a float.
    let mut text = value.to_string();
    if value.scale() == 0 {
        text.push_str(".0");
    }
    text.parse().map(Json::Number)
}

fn row(table: &FocusTable, index: usize) -> Result<Json, serde_json::Error> {
    let mut fields = IndexMap::with_capacity(table.columns.len());
    for column in &table.columns {
        let value = match &column.values {
            ColumnValues::Decimal(values) => values
                .get(index)
                .copied()
                .flatten()
                .map(decimal)
                .transpose()?,
            ColumnValues::Text(values) => values.get(index).cloned().flatten().map(Json::Text),
            ColumnValues::Timestamp(values) => values
                .get(index)
                .copied()
                .flatten()
                .map(|time| Json::Text(time.and_utc().to_rfc3339())),
        };
        fields.insert(column.name.to_owned(), value.unwrap_or(Json::Null));
    }
    Ok(Json::Object(fields))
}
