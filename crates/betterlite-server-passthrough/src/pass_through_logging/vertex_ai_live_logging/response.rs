use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_logging::fields::usage::Usage;
use betterlite_logging::fields::usage::project::usage_json;
use betterlite_models::decisions::Json;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde_json::Number;

pub(crate) fn stand_in(
    start_time: DateTime<FixedOffset>,
    model: &str,
    usage: &Usage,
    response_cost: Option<Decimal>,
) -> Json {
    let mut fields = IndexMap::new();
    fields.insert(
        "id".to_owned(),
        Json::Text(format!("vertex-ai-live-{}", epoch_repr(&start_time))),
    );
    fields.insert(
        "object".to_owned(),
        Json::Text("chat.completion".to_owned()),
    );
    fields.insert(
        "created".to_owned(),
        Json::Number(Number::from(created(&start_time))),
    );
    fields.insert("model".to_owned(), Json::Text(model.to_owned()));
    fields.insert("usage".to_owned(), usage_json(usage));
    fields.insert("choices".to_owned(), Json::List(Vec::new()));
    if let Some(cost) = response_cost {
        let mut hidden = IndexMap::new();
        hidden.insert("response_cost".to_owned(), decimal_json(cost));
        fields.insert("_hidden_params".to_owned(), Json::Object(hidden));
    }
    Json::Object(fields)
}

// Python renders the epoch seconds as a float: a whole second keeps ".0" and a fraction loses trailing zeros.
pub(crate) fn epoch_repr(start_time: &DateTime<FixedOffset>) -> String {
    let seconds = start_time.timestamp();
    let micros = start_time.timestamp_subsec_micros();
    if micros == 0 {
        return format!("{seconds}.0");
    }
    if seconds >= 0 {
        let fraction = format!("{micros:06}");
        return format!("{seconds}.{}", fraction.trim_end_matches('0'));
    }
    let fraction = format!("{:06}", 1_000_000_u32.saturating_sub(micros));
    let whole = seconds.saturating_add(1).saturating_neg();
    format!("-{whole}.{}", fraction.trim_end_matches('0'))
}

// int() cuts toward zero, so a negative epoch with a fraction moves up to the next whole second.
pub(crate) const fn created(start_time: &DateTime<FixedOffset>) -> i64 {
    let seconds = start_time.timestamp();
    if seconds < 0 && start_time.timestamp_subsec_micros() > 0 {
        return seconds.saturating_add(1);
    }
    seconds
}
