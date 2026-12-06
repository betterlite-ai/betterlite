use chrono::NaiveDateTime;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::Serialize;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct BudgetListItem {
    pub budget_id: String,
    #[serde(default, with = "rust_decimal::serde::arbitrary_precision_option")]
    pub max_budget: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::arbitrary_precision_option")]
    pub soft_budget: Option<Decimal>,
    #[serde(default)]
    pub tpm_limit: Option<i64>,
    #[serde(default)]
    pub rpm_limit: Option<i64>,
    #[serde(default)]
    pub tpd_limit: Option<i64>,
    #[serde(default)]
    pub budget_duration: Option<String>,
    #[serde(
        default,
        with = "serde_with::As::<Option<serde_with::TryFromIntoRef<WireTimestamp>>>"
    )]
    pub budget_reset_at: Option<NaiveDateTime>,
    #[serde(with = "serde_with::As::<serde_with::TryFromIntoRef<WireTimestamp>>")]
    pub created_at: NaiveDateTime,
    #[serde(with = "serde_with::As::<serde_with::TryFromIntoRef<WireTimestamp>>")]
    pub updated_at: NaiveDateTime,
}

// Python's datetime.isoformat() prints a naive timestamp without an offset and with six fractional digits only when they are nonzero
#[derive(Deserialize, Serialize)]
#[serde(transparent)]
struct WireTimestamp(String);

impl From<&NaiveDateTime> for WireTimestamp {
    fn from(value: &NaiveDateTime) -> Self {
        if value.and_utc().timestamp_subsec_micros() == 0 {
            return Self(value.format("%Y-%m-%dT%H:%M:%S").to_string());
        }
        Self(value.format("%Y-%m-%dT%H:%M:%S%.6f").to_string())
    }
}

impl TryFrom<WireTimestamp> for NaiveDateTime {
    type Error = chrono::ParseError;

    fn try_from(value: WireTimestamp) -> Result<Self, Self::Error> {
        NaiveDateTime::parse_from_str(&value.0, "%Y-%m-%dT%H:%M:%S%.f")
    }
}
