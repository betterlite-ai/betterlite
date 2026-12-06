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
    #[serde(default, with = "naive_isoformat::optional")]
    pub budget_reset_at: Option<NaiveDateTime>,
    #[serde(with = "naive_isoformat")]
    pub created_at: NaiveDateTime,
    #[serde(with = "naive_isoformat")]
    pub updated_at: NaiveDateTime,
}

// Python's datetime.isoformat() prints a naive timestamp without an offset and with six fractional digits only when they are nonzero
mod naive_isoformat {
    use chrono::NaiveDateTime;
    use serde::Deserialize as _;
    use serde::Deserializer;
    use serde::Serializer;
    use serde::de::Error as _;

    const SECONDS: &str = "%Y-%m-%dT%H:%M:%S";
    const MICROSECONDS: &str = "%Y-%m-%dT%H:%M:%S%.6f";
    const TRACE: &str = "%Y-%m-%dT%H:%M:%S%.f";

    fn text(value: NaiveDateTime) -> String {
        let format = if value.and_utc().timestamp_subsec_micros() == 0 {
            SECONDS
        } else {
            MICROSECONDS
        };
        value.format(format).to_string()
    }

    fn parse(raw: &str) -> Option<NaiveDateTime> {
        NaiveDateTime::parse_from_str(raw, TRACE).ok()
    }

    pub(super) fn serialize<S>(value: &NaiveDateTime, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&text(*value))
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<NaiveDateTime, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        parse(&raw).ok_or_else(|| D::Error::custom(format!("invalid timestamp {raw:?}")))
    }

    pub(super) mod optional {
        use chrono::NaiveDateTime;
        use serde::Deserialize as _;
        use serde::Deserializer;
        use serde::Serializer;
        use serde::de::Error as _;

        pub(in super::super) fn serialize<S>(
            value: &Option<NaiveDateTime>,
            serializer: S,
        ) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            match value {
                Some(at) => super::serialize(at, serializer),
                None => serializer.serialize_none(),
            }
        }

        pub(in super::super) fn deserialize<'de, D>(
            deserializer: D,
        ) -> Result<Option<NaiveDateTime>, D::Error>
        where
            D: Deserializer<'de>,
        {
            let raw = Option::<String>::deserialize(deserializer)?;
            raw.map(|text| {
                super::parse(&text)
                    .ok_or_else(|| D::Error::custom(format!("invalid timestamp {text:?}")))
            })
            .transpose()
        }
    }
}
