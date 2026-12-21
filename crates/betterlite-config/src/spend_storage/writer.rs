use super::DISABLE_SPEND_LOGS_PATH;
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::resolve_number;
use crate::sections::auth_model_budgets::parse_budget;
use crate::sections::settings::JsonValue;
use rust_decimal::Decimal;
use serde::Deserialize;

const MAX_BUDGET_PATH: &str = "litellm_settings.max_budget";

// The three YAML states of general_settings.disable_spend_logs, kept apart so an absent key never reads as a null the file wrote.
#[derive(Debug, Default, Deserialize)]
#[serde(untagged)]
pub(super) enum SpendLogSwitch {
    Present(JsonValue),
    #[default]
    Absent,
}

// proxy_server's disable_spend_logs starts False, general_settings replaces it only when the key is there, and an explicit null is neither False nor True.
pub(super) fn disable_spend_logs(configured: &SpendLogSwitch) -> Result<Option<bool>, ConfigError> {
    match configured {
        SpendLogSwitch::Absent => Ok(Some(false)),
        SpendLogSwitch::Present(JsonValue::Null) => Ok(None),
        SpendLogSwitch::Present(JsonValue::Bool(flag)) => Ok(Some(*flag)),
        SpendLogSwitch::Present(
            JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        ) => Err(ConfigError::InvalidScalar {
            path: DISABLE_SPEND_LOGS_PATH.to_owned(),
            value: false,
        }),
    }
}

// litellm takes max_budget as a number or an os.environ reference; an absent one leaves zero
pub(super) fn max_budget<L>(
    configured: Option<JsonValue>,
    lookup: &L,
) -> Result<Decimal, ConfigError>
where
    L: EnvironmentLookup,
{
    let amount = resolve_number(
        configured.map(budget_number).transpose()?,
        MAX_BUDGET_PATH,
        lookup,
        parse_budget,
    )?;
    Ok(amount.unwrap_or(Decimal::ZERO))
}

fn budget_number(configured: JsonValue) -> Result<RawNumber, ConfigError> {
    let number = match configured {
        JsonValue::Number(number) => number.as_f64().map(RawNumber::Float),
        JsonValue::String(text) => Some(RawNumber::Text(text)),
        JsonValue::Bool(flag) => Some(RawNumber::Boolean(flag)),
        JsonValue::Null | JsonValue::Array(_) | JsonValue::Object(_) => None,
    };
    number.ok_or_else(|| ConfigError::InvalidScalar {
        path: MAX_BUDGET_PATH.to_owned(),
        value: false,
    })
}
