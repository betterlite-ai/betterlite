use betterlite_config::sections::settings::JsonValue;
use rust_decimal::Decimal;

use super::AppliedStrategy;
use crate::lar1_routing::thresholds::{ThresholdArgs, Thresholds};
use crate::router_runtime_settings::error::RouterSettingsError;
use crate::strategy_dispatch::args::{LatencyArgs, SelectorArgs};
use crate::strategy_dispatch::strategy::RoutingStrategy;

const PATH: &str = "router_settings.routing_strategy_args";

impl AppliedStrategy {
    // Percentile validation belongs to the dispatch so an args-only update can retain the active selector.
    pub fn decode(
        strategy: RoutingStrategy,
        args: &JsonValue,
    ) -> Result<Self, RouterSettingsError> {
        let mut applied = Self {
            strategy,
            args: SelectorArgs::defaults_for(strategy),
            thresholds: Thresholds::default(),
        };
        if args.is_null()
            || (applied.args == SelectorArgs::Fixed && strategy != RoutingStrategy::Lar1)
        {
            return Ok(applied);
        }
        if !args.is_object() {
            return Err(invalid(format!("{PATH} must be an object, got {args}")));
        }
        match &mut applied.args {
            SelectorArgs::Usage(usage) => {
                if let Some(ttl) = args.get("ttl").filter(|value| !value.is_null()) {
                    usage.ttl_seconds = integer("ttl", ttl)?;
                }
            }
            SelectorArgs::Latency(latency) => read_latency(args, latency)?,
            SelectorArgs::Fixed => {
                let configured = ThresholdArgs {
                    low: threshold(args, "confidence_threshold_low")?,
                    medium: threshold(args, "confidence_threshold_medium")?,
                    high: threshold(args, "confidence_threshold_high")?,
                };
                applied.thresholds = Thresholds::from_args(Some(&configured))
                    .map_err(|error| invalid(error.to_string()))?;
            }
        }
        Ok(applied)
    }

    pub fn validate(
        strategy: RoutingStrategy,
        args: &JsonValue,
    ) -> Result<(), RouterSettingsError> {
        let supplied = Self::decode(strategy, args)?;
        SelectorArgs::for_strategy(strategy, Some(supplied.args))
            .map_err(|error| invalid(error.to_string()))?;
        Ok(())
    }
}

fn invalid(message: String) -> RouterSettingsError {
    RouterSettingsError::Target {
        name: "routing_strategy_args".to_owned(),
        message,
    }
}

fn read_latency(args: &JsonValue, latency: &mut LatencyArgs) -> Result<(), RouterSettingsError> {
    if let Some(ttl) = args.get("ttl").filter(|value| !value.is_null()) {
        latency.ttl_seconds = number("ttl", ttl)?;
    }
    if let Some(buffer) = args
        .get("lowest_latency_buffer")
        .filter(|value| !value.is_null())
    {
        latency.lowest_latency_buffer = number("lowest_latency_buffer", buffer)?;
    }
    if let Some(percentile) = args.get("ttft_percentile").filter(|value| !value.is_null()) {
        latency.ttft_percentile = Some(number("ttft_percentile", percentile)?);
    }
    if let Some(size) = args
        .get("max_latency_list_size")
        .filter(|value| !value.is_null())
    {
        let count = integer("max_latency_list_size", size)?;
        latency.max_latency_list_size = u32::try_from(count).map_err(|_error| {
            invalid(format!(
                "{PATH}.max_latency_list_size must be a non-negative 32-bit integer, got {size}"
            ))
        })?;
    }
    Ok(())
}

fn number(name: &str, value: &JsonValue) -> Result<f64, RouterSettingsError> {
    value
        .as_f64()
        .ok_or_else(|| invalid(format!("{PATH}.{name} must be a number, got {value}")))
}

fn integer(name: &str, value: &JsonValue) -> Result<i64, RouterSettingsError> {
    if let Some(count) = value.as_i64() {
        return Ok(count);
    }
    let text = value.to_string();
    text.strip_suffix(".0")
        .and_then(|whole| whole.parse().ok())
        .ok_or_else(|| invalid(format!("{PATH}.{name} must be an integer, got {value}")))
}

fn threshold(args: &JsonValue, name: &str) -> Result<Option<Decimal>, RouterSettingsError> {
    let Some(JsonValue::Number(value)) = args.get(name) else {
        return Ok(None);
    };
    Decimal::from_str_exact(&value.to_string())
        .map(Some)
        .map_err(|_error| {
            invalid(format!(
                "{PATH}.{name} is not a representable number: {value}"
            ))
        })
}
