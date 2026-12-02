use std::collections::BTreeMap;

use betterlite_auth::model_budget_values::amount_text::amount_from_text;
use betterlite_auth::model_budget_values::spend_reads::CachedSpend;
use betterlite_models::decisions::Json;
use betterlite_redis::cache_primitives::decode::CachedValue;
use rust_decimal::Decimal;

// serde writes a float under arbitrary_precision as this one-entry object, and the Redis decoder hands it back that way
const NUMBER_KEY: &str = "$serde_json::private::Number";

// the in-memory tier keeps a spend as a number, and anything else reads as the TypeError float() would raise
pub(crate) fn spend_from_json(value: &Json) -> Option<CachedSpend> {
    match value {
        Json::Null => None,
        Json::Bool(flag) => Some(CachedSpend::Number(Decimal::from(u8::from(*flag)))),
        Json::Number(number) => Some(
            amount_from_text(&number.to_string())
                .map_or(CachedSpend::Unreadable, CachedSpend::Number),
        ),
        Json::Text(text) => Some(CachedSpend::Text(text.clone())),
        Json::List(_) => Some(CachedSpend::Unreadable),
        Json::Object(_) => Some(CachedSpend::Unreadable),
    }
}

// redis_cache.async_get_cache: a JSON float arrives as the marker object and float() would still read it
pub(crate) fn spend_from_cached_value(value: CachedValue) -> Option<CachedSpend> {
    match value {
        CachedValue::Null => None,
        CachedValue::Boolean(flag) => Some(CachedSpend::Number(Decimal::from(u8::from(flag)))),
        CachedValue::Number(number) => Some(
            amount_from_text(&number.to_string())
                .map_or(CachedSpend::Unreadable, CachedSpend::Number),
        ),
        CachedValue::Text(text) => Some(CachedSpend::Text(text)),
        CachedValue::Array(_) => Some(CachedSpend::Unreadable),
        CachedValue::Object(fields) => Some(marker_spend(&fields)),
    }
}

fn marker_spend(fields: &BTreeMap<String, CachedValue>) -> CachedSpend {
    match fields.get(NUMBER_KEY) {
        Some(CachedValue::Text(digits)) if fields.len() == 1 => {
            amount_from_text(digits).map_or(CachedSpend::Unreadable, CachedSpend::Number)
        }
        Some(
            CachedValue::Null
            | CachedValue::Boolean(_)
            | CachedValue::Number(_)
            | CachedValue::Text(_)
            | CachedValue::Array(_)
            | CachedValue::Object(_),
        )
        | None => CachedSpend::Unreadable,
    }
}
