use std::collections::BTreeMap;

use betterlite_models::price_fields::decimal_lexeme::parse_decimal_lexeme;
use rust_decimal::Decimal;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;
use crate::sections::settings::JsonValue;
use serde::Deserialize as _;

const ENV_MARKER: &str = "os.environ/";
const STORE_MODEL_IN_DB: &str = "STORE_MODEL_IN_DB";
const STORE_MODEL_IN_DB_PATH: &str = "general_settings.store_model_in_db";
const DISCOUNT_PATH: &str = "litellm_settings.cost_discount_config";
const MARGIN_PATH: &str = "litellm_settings.cost_margin_config";

pub type CostAdjustmentMap = BTreeMap<String, CostAdjustmentValue>;

#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(untagged)]
pub enum CostAdjustmentValue {
    Null,
    Boolean(bool),
    Number(serde_json::Number),
    Text(String),
    Object(BTreeMap<String, Self>),
    Array(Vec<Self>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::Display)]
#[strum(serialize_all = "snake_case")]
pub enum AdjustmentField {
    Percentage,
    FixedAmount,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarginFieldEntry {
    Absent,
    Number(Decimal),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdjustmentEntry {
    Percent(Decimal),
    Split {
        percentage: MarginFieldEntry,
        fixed_amount: MarginFieldEntry,
    },
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdjustmentKind {
    Discount,
    Margin,
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct Raw {
    #[serde(default)]
    pub general_settings: General,
    #[serde(default)]
    pub litellm_settings: Global,
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct General {
    #[serde(default)]
    pub store_model_in_db: Option<StorageFlag>,
}

// LiteLLM resolves os.environ/ references across the whole config before it reads the flag
#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
pub enum StorageFlag {
    Literal(bool),
    Text(String),
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct Global {
    #[serde(default)]
    pub cost_discount_config: CostAdjustmentMap,
    #[serde(default)]
    pub cost_margin_config: CostAdjustmentMap,
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub store_model_in_db: bool,
    pub cost_discount_config: BTreeMap<String, AdjustmentEntry>,
    pub cost_margin_config: BTreeMap<String, AdjustmentEntry>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            store_model_in_db: effective_storage(self.general_settings.store_model_in_db, lookup)?,
            cost_discount_config: resolve_adjustment_entries(
                AdjustmentKind::Discount,
                DISCOUNT_PATH,
                self.litellm_settings.cost_discount_config,
            )?,
            cost_margin_config: resolve_adjustment_entries(
                AdjustmentKind::Margin,
                MARGIN_PATH,
                self.litellm_settings.cost_margin_config,
            )?,
        })
    }
}

// a stored litellm_settings row holds the map the config file does, so it goes through the same entry parser
pub fn parse_stored_adjustments(
    kind: AdjustmentKind,
    value: &JsonValue,
) -> Result<BTreeMap<String, AdjustmentEntry>, ConfigError> {
    let prefix = match kind {
        AdjustmentKind::Discount => DISCOUNT_PATH,
        AdjustmentKind::Margin => MARGIN_PATH,
    };
    // setattr with None turns the adjustment off, since the cost calculator skips a falsy map
    if value.is_null() {
        return Ok(BTreeMap::new());
    }
    let config =
        CostAdjustmentMap::deserialize(value).map_err(|_error| ConfigError::InvalidScalar {
            path: prefix.to_owned(),
            value: false,
        })?;
    resolve_adjustment_entries(kind, prefix, config)
}

pub fn resolve_adjustment_entries(
    kind: AdjustmentKind,
    prefix: &str,
    config: CostAdjustmentMap,
) -> Result<BTreeMap<String, AdjustmentEntry>, ConfigError> {
    let mut resolved = BTreeMap::new();
    let mut paths = Vec::new();
    for (provider, value) in config {
        let path = format!("{prefix}.{provider}");
        if let Some(entry) = adjustment_entry(kind, &path, &value, &mut paths) {
            resolved.insert(provider, entry);
        }
    }
    if paths.is_empty() {
        Ok(resolved)
    } else {
        Err(ConfigError::Unsupported { paths })
    }
}

fn parse_adjustment_decimal(lexeme: &str, path: &str, paths: &mut Vec<String>) -> Option<Decimal> {
    let Ok(value) = parse_decimal_lexeme(lexeme) else {
        paths.push(path.to_owned());
        return None;
    };
    Some(value)
}

fn adjustment_entry(
    kind: AdjustmentKind,
    path: &str,
    value: &CostAdjustmentValue,
    paths: &mut Vec<String>,
) -> Option<AdjustmentEntry> {
    match value {
        CostAdjustmentValue::Number(number) => {
            let percent = parse_adjustment_decimal(&number.to_string(), path, paths)?;
            Some(AdjustmentEntry::Percent(percent))
        }
        CostAdjustmentValue::Object(entries) if matches!(kind, AdjustmentKind::Margin) => {
            Some(AdjustmentEntry::Split {
                percentage: margin_field(path, entries, AdjustmentField::Percentage, paths),
                fixed_amount: margin_field(path, entries, AdjustmentField::FixedAmount, paths),
            })
        }
        CostAdjustmentValue::Null
        | CostAdjustmentValue::Boolean(_)
        | CostAdjustmentValue::Text(_)
        | CostAdjustmentValue::Object(_)
        | CostAdjustmentValue::Array(_) => Some(AdjustmentEntry::Unsupported),
    }
}

fn margin_field(
    path: &str,
    entries: &BTreeMap<String, CostAdjustmentValue>,
    field: AdjustmentField,
    paths: &mut Vec<String>,
) -> MarginFieldEntry {
    let field_path = || format!("{path}.{field}");
    match entries.get(field.to_string().as_str()) {
        None | Some(CostAdjustmentValue::Boolean(_)) => MarginFieldEntry::Absent,
        Some(CostAdjustmentValue::Number(number)) => {
            parse_adjustment_decimal(&number.to_string(), &field_path(), paths)
                .map_or(MarginFieldEntry::Absent, MarginFieldEntry::Number)
        }
        Some(CostAdjustmentValue::Text(text)) => {
            parse_adjustment_decimal(text.trim(), &field_path(), paths)
                .map_or(MarginFieldEntry::Absent, MarginFieldEntry::Number)
        }
        Some(
            CostAdjustmentValue::Null
            | CostAdjustmentValue::Object(_)
            | CostAdjustmentValue::Array(_),
        ) => {
            paths.push(field_path());
            MarginFieldEntry::Absent
        }
    }
}

// LiteLLM turns storage on from STORE_MODEL_IN_DB or the setting itself, and a null setting stays off.
fn effective_storage<L>(configured: Option<StorageFlag>, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    let from_env = betterlite_env::flag(
        STORE_MODEL_IN_DB,
        &lookup.lookup(STORE_MODEL_IN_DB).unwrap_or_default(),
    )?
    .unwrap_or(false);
    let stored = match configured {
        Some(StorageFlag::Literal(flag)) => flag,
        Some(StorageFlag::Text(reference)) => referenced_storage(&reference, lookup)?,
        None => false,
    };
    Ok(from_env || stored)
}

fn referenced_storage<L>(reference: &str, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(variable) = reference.strip_prefix(ENV_MARKER) else {
        return Err(ConfigError::InvalidScalar {
            path: STORE_MODEL_IN_DB_PATH.to_owned(),
            value: false,
        });
    };
    let resolved = resolve_string(reference.to_owned(), STORE_MODEL_IN_DB_PATH, lookup)?;
    Ok(betterlite_env::flag(variable, &resolved)?.unwrap_or(false))
}

mod tests;
