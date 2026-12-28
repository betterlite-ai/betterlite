use std::{collections::BTreeSet, mem};

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_with::{VecSkipError, serde_as};

use betterlite_models::decisions::Json;
use betterlite_models::price_fields::nested::{HoursUtc, Weekday};
use betterlite_models::token_rates::deployment::{DeploymentPricing, DeploymentPricingInput};

use crate::loader::{ConfigError, EnvironmentLookup, parse_view};
use crate::raw::RawNumber;
use crate::resolve::{parse_money, resolve_number, resolve_string};
use crate::sections::Section;

mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct ModelList<V> {
    // the path form keeps a plain default out of the impl's bounds, so the Json view needs no Default on V
    #[serde(default = "Vec::new")]
    model_list: Vec<RawDeployment<V>>,
}

#[derive(Debug, Deserialize)]
struct RawDeployment<V> {
    // the input struct itself, not an Option: a "?" path would hide unknown keys from the unsupported report
    #[serde(default = "DeploymentPricingInput::default")]
    litellm_params: DeploymentPricingInput<V>,
    #[serde(default = "RawInfo::default")]
    model_info: RawInfo<V>,
}

#[derive(Debug, Deserialize)]
struct RawInfo<V> {
    // Rates stay as text until environment references are resolved.
    off_peak_pricing: Option<Schedule<String>>,
    output_cost_per_token: Option<V>,
    tiered_pricing: Option<Json>,
}

impl<V> Default for RawInfo<V> {
    fn default() -> Self {
        Self {
            off_peak_pricing: None,
            output_cost_per_token: None,
            tiered_pricing: None,
        }
    }
}

#[serde_as]
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct OffPeakWindow {
    hours_utc: Option<HoursUtc>,
    // An empty list matches no day, while an absent list matches every day.
    #[serde_as(as = "Option<VecSkipError<_>>")]
    weekdays: Option<Vec<Weekday>>,
}

// The default cache rate applies only when the cache-read key is absent.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Schedule<Rate> {
    hours_utc: Option<HoursUtc>,
    windows: Option<Vec<OffPeakWindow>>,
    weekday_timezone: Option<String>,
    input_cost_per_token: Option<Rate>,
    output_cost_per_token: Option<Rate>,
    cache_read_input_token_cost: Option<Rate>,
    #[serde(rename = "cache_creation_input_token_cost")]
    cache_create_token: Option<Rate>,
    #[serde(rename = "output_cost_per_reasoning_token")]
    output_reasoning_token: Option<Rate>,
}

fn resolve_hours(
    hours: &mut HoursUtc,
    path: &str,
    lookup: &dyn EnvironmentLookup,
) -> Result<(), ConfigError> {
    match hours {
        HoursUtc::One(hour) => *hour = resolve_string(mem::take(hour), path, lookup)?,
        HoursUtc::Many(list) => {
            for (index, hour) in list.iter_mut().enumerate() {
                *hour = resolve_string(mem::take(hour), &format!("{path}.{index}"), lookup)?;
            }
        }
    }
    Ok(())
}

impl Schedule<String> {
    fn resolve(
        mut self,
        index: usize,
        lookup: &dyn EnvironmentLookup,
    ) -> Result<Schedule<Decimal>, ConfigError> {
        let base = format!("model_list.{index}.model_info.off_peak_pricing");
        if let Some(hours) = &mut self.hours_utc {
            resolve_hours(hours, &format!("{base}.hours_utc"), lookup)?;
        }
        for (slot, window) in self.windows.iter_mut().flatten().enumerate() {
            if let Some(hours) = &mut window.hours_utc {
                let path = format!("{base}.windows.{slot}.hours_utc");
                resolve_hours(hours, &path, lookup)?;
            }
        }
        let rate = |name: &str, value: Option<String>| {
            let path = format!("{base}.{name}");
            resolve_number(value.map(RawNumber::Text), &path, lookup, parse_money)
        };
        Ok(Schedule {
            hours_utc: self.hours_utc,
            windows: self.windows,
            weekday_timezone: self
                .weekday_timezone
                .map(|zone| resolve_string(zone, &format!("{base}.weekday_timezone"), lookup))
                .transpose()?,
            input_cost_per_token: rate("input_cost_per_token", self.input_cost_per_token)?,
            output_cost_per_token: rate("output_cost_per_token", self.output_cost_per_token)?,
            cache_read_input_token_cost: rate(
                "cache_read_input_token_cost",
                self.cache_read_input_token_cost,
            )?,
            cache_create_token: rate("cache_creation_input_token_cost", self.cache_create_token)?,
            output_reasoning_token: rate(
                "output_cost_per_reasoning_token",
                self.output_reasoning_token,
            )?,
        })
    }
}

// A price's own text, so a long fraction reaches Decimal exactly; a list or a table fails this view at parse time.
pub type Raw = ModelList<String>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub deployments: Vec<DeploymentPricing>,
    // Keep model_info rates separate so routing strategies still see only the declared parameter prices.
    pub off_peak: Vec<Option<Schedule<Decimal>>>,
    pub info_rates: Vec<InfoRates>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InfoRates {
    output_token: Option<Decimal>,
    tiered_pricing: Option<Json>,
}

#[derive(Serialize)]
pub struct ConfiguredPrices<'config> {
    #[serde(flatten)]
    params: DeploymentPricing,
    #[serde(skip_serializing_if = "Option::is_none")]
    off_peak_pricing: Option<&'config Schedule<Decimal>>,
}

impl ConfiguredPrices<'_> {
    // A schedule alone needs a base rate for the cost calculator to select the deployment.
    #[must_use]
    pub const fn inherits_base_rates(&self) -> bool {
        self.off_peak_pricing.is_some()
            && self.params.input_token.is_none()
            && self.params.input_second.is_none()
            && self.params.per_second.is_none()
            && self.params.tiered_pricing.is_none()
    }
}

impl Settings {
    #[must_use]
    pub fn deployment_rates(
        &self,
        index: usize,
        info_input: Option<Decimal>,
    ) -> Option<DeploymentPricing> {
        let mut params = self.deployments.get(index)?.clone();
        let info = self.info_rates.get(index)?;
        params.input_token = params.input_token.or(info_input);
        params.output_token = params.output_token.or(info.output_token);
        params.tiered_pricing = params
            .tiered_pricing
            .or_else(|| info.tiered_pricing.clone());
        Some(params)
    }

    #[must_use]
    pub fn configured_prices(
        &self,
        index: usize,
        info_input: Option<Decimal>,
    ) -> Option<ConfiguredPrices<'_>> {
        Some(ConfiguredPrices {
            params: self.deployment_rates(index, info_input)?,
            off_peak_pricing: self.off_peak.get(index)?.as_ref(),
        })
    }
}

impl Section for ModelList<String> {
    type Settings = Settings;

    fn parse(source: &str) -> Result<(Self, BTreeSet<String>), ConfigError> {
        match parse_view::<Self>(source) {
            Ok(parsed) => Ok(parsed),
            Err(strict) => {
                // the text view stops at a list or a table, so the Json view finds which price key it was
                let Ok((loose, _ignored)) = parse_view::<ModelList<Json>>(source) else {
                    return Err(strict);
                };
                first_container_path(&loose).map_or_else(
                    || Err(strict),
                    |path| Err(ConfigError::InvalidScalar { path, value: false }),
                )
            }
        }
    }

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut deployments = Vec::with_capacity(self.model_list.len());
        let mut off_peak = Vec::with_capacity(self.model_list.len());
        let mut info_rates = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            let pricing = deployment.litellm_params.into_pricing(|wire, value| {
                let path = format!("model_list.{index}.litellm_params.{wire}");
                resolve_number(value.map(RawNumber::Text), &path, lookup, parse_money)
            })?;
            deployments.push(pricing);
            let info = deployment.model_info;
            let path = format!("model_list.{index}.model_info.output_cost_per_token");
            let output = info.output_cost_per_token.map(RawNumber::Text);
            info_rates.push(InfoRates {
                output_token: resolve_number(output, &path, lookup, parse_money)?,
                tiered_pricing: info.tiered_pricing,
            });
            off_peak.push(
                info.off_peak_pricing
                    .map(|value| value.resolve(index, lookup))
                    .transpose()?,
            );
        }
        Ok(Settings {
            deployments,
            off_peak,
            info_rates,
        })
    }
}

fn first_container_path(loose: &ModelList<Json>) -> Option<String> {
    for (index, deployment) in loose.model_list.iter().enumerate() {
        for (wire, value) in deployment.litellm_params.scalar_prices() {
            if matches!(value, Some(Json::List(_) | Json::Object(_))) {
                return Some(format!("model_list.{index}.litellm_params.{wire}"));
            }
        }
        if matches!(
            deployment.model_info.output_cost_per_token,
            Some(Json::List(_) | Json::Object(_))
        ) {
            return Some(format!(
                "model_list.{index}.model_info.output_cost_per_token"
            ));
        }
    }
    None
}
