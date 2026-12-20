use betterlite_db::daily_activity_contracts::ExportRow;
use rust_decimal::Decimal;
use serde::Serialize;

// json.dumps(jsonable_encoder(row), separators=(",", ":")): the 17 fields in order, None as null
#[derive(Serialize)]
struct Row<'row> {
    date: &'row str,
    entity_id: &'row str,
    entity_alias: Option<&'row str>,
    api_key: Option<&'row str>,
    key_alias: Option<&'row str>,
    user_id: Option<&'row str>,
    user_email: Option<&'row str>,
    model: Option<&'row str>,
    #[serde(with = "rust_decimal::serde::float")]
    spend: Decimal,
    #[serde(with = "rust_decimal::serde::float")]
    flat_cost: Decimal,
    prompt_tokens: i64,
    completion_tokens: i64,
    api_requests: i64,
    successful_requests: i64,
    failed_requests: i64,
    cache_read_input_tokens: i64,
    cache_creation_input_tokens: i64,
}

pub fn row(row: &ExportRow) -> Result<String, serde_json::Error> {
    serde_json::to_string(&Row {
        date: &row.date,
        entity_id: &row.entity_id,
        entity_alias: row.entity_alias.as_deref(),
        api_key: row.api_key.as_deref(),
        key_alias: row.key_alias.as_deref(),
        user_id: row.user_id.as_deref(),
        user_email: row.user_email.as_deref(),
        model: row.model.as_deref(),
        spend: row.spend,
        flat_cost: row.flat_cost,
        prompt_tokens: row.prompt_tokens,
        completion_tokens: row.completion_tokens,
        api_requests: row.api_requests,
        successful_requests: row.successful_requests,
        failed_requests: row.failed_requests,
        cache_read_input_tokens: row.cache_read_input_tokens,
        cache_creation_input_tokens: row.cache_creation_input_tokens,
    })
}
