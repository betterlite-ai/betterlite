use std::collections::BTreeMap;
use std::iter::once;
use std::sync::Arc;

use betterlite_config::loader::ConfigError;
use betterlite_config::sections::deployment_affinity::CheckNames;
use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_config::sections::fallback_plans::one_group_entries;
use betterlite_config::sections::retry_policy::{RawPolicy, group_policies};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::{
    Section, deployment_catalog, latency_observations, tag_routing, usage_routing,
    usage_v2_accounting, weighted_failover,
};
use indexmap::IndexMap;

use crate::cooldown_decisions::failure::Seconds;
use crate::retry_policy::backoff::BackoffSettings;
use crate::retry_policy::policy::{RetryPolicies, RetryPolicy};
use crate::router_runtime_settings::error::{AppliedValueError, RouterSettingsError};
use crate::routing_timeouts::plan::RouterTimeouts;
use crate::routing_timeouts::seconds::Seconds as TimeoutSeconds;
use crate::static_eligibility::optional::OptionalPreCallCheck;
use crate::strategy_dispatch::args::{LatencyArgs, SelectorArgs, UsageArgs};
use crate::strategy_dispatch::error::StrategyDispatchError;
use crate::strategy_dispatch::strategy::RoutingStrategy;

const ROUTING_STRATEGY: &str = "routing_strategy";
const ROUTING_ARGS: &str = "routing_strategy_args";

// The Router attributes update_settings replaces with setattr and the router reads again on its next call; None keeps the startup value
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppliedSettings {
    pub model_group_alias: Option<IndexMap<String, deployment_catalog::GroupAlias>>,
    pub enable_weighted_failover: Option<bool>,
    pub enable_tag_filtering: Option<bool>,
    pub tag_routing_prefix: Option<String>,
    pub allowed_fails: Option<u32>,
    pub cooldown_time: Option<Seconds>,
    pub num_retries: Option<i64>,
    pub timeout: Option<TimeoutSeconds>,
    pub retry_after: Option<f64>,
    pub retry_policy: Option<RetryPolicy>,
    pub model_group_retry_policy: Option<BTreeMap<String, RetryPolicy>>,
    pub fallbacks: Option<Vec<FallbackChainEntry>>,
    pub context_window_fallbacks: Option<Vec<FallbackChainEntry>>,
    // set_optional_pre_call_checks reads no Router attribute, so the running router reconciles its checks from this list
    pub optional_pre_call_checks: Option<Vec<OptionalPreCallCheck>>,
    // update_settings re-inits the selectors from the stored strategy and its arguments
    pub strategy: Option<AppliedStrategy>,
}

// the inputs routing_strategy_init builds a selector from; None arguments take the strategy's defaults
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AppliedStrategy {
    pub strategy: RoutingStrategy,
    pub args: Option<SelectorArgs>,
}

// The applied values of the router a reader serves, taken again on every decision
pub trait AppliedSource: Send + Sync {
    fn applied(&self) -> Arc<AppliedSettings>;
}

impl AppliedSettings {
    // the values RouterRuntimeSettings stored, int_setting's integers among them, each parsed the way the config section parses it
    pub fn from_values(values: &BTreeMap<String, JsonValue>) -> Result<Self, RouterSettingsError> {
        let mut applied = Self::default();
        for (key, value) in values {
            applied
                .apply(key, value)
                .map_err(|error| RouterSettingsError::Target {
                    name: key.clone(),
                    message: error.to_string(),
                })?;
        }
        applied.strategy =
            applied_strategy(values).map_err(|error| RouterSettingsError::Target {
                name: ROUTING_STRATEGY.to_owned(),
                message: error.to_string(),
            })?;
        Ok(applied)
    }

    fn apply(&mut self, key: &str, value: &JsonValue) -> Result<(), AppliedValueError> {
        match key {
            "allowed_fails" => {
                let fails = integer_value(value)?;
                // the decision cools once fails > allowed_fails, so a negative count acts as 0 and no counter gets past u32
                self.allowed_fails = Some(u32::try_from(fails.max(0_i64)).unwrap_or(u32::MAX));
            }
            "cooldown_time" => self.cooldown_time = Some(Seconds(number_value(value)?)),
            "num_retries" => self.num_retries = Some(integer_value(value)?),
            "timeout" => self.timeout = Some(TimeoutSeconds::new(key, number_value(value)?)?),
            "retry_after" => self.retry_after = Some(number_value(value)?),
            "retry_policy" => self.retry_policy = Some(retry_policy(value)?),
            "model_group_retry_policy" => {
                self.model_group_retry_policy = Some(group_retry_policies(value)?);
            }
            "fallbacks" => {
                let entries = one_group_entries(chain_entries(value)?, "router_settings.fallbacks");
                self.fallbacks = Some(entries?);
            }
            "context_window_fallbacks" => {
                self.context_window_fallbacks = Some(chain_entries(value)?);
            }
            "optional_pre_call_checks" => self.optional_pre_call_checks = pre_call_checks(value)?,
            "model_group_alias" => {
                let aliases = section::<deployment_catalog::Raw>(&[(key, value)])?;
                self.model_group_alias = Some(aliases.model_group_alias);
            }
            "enable_weighted_failover" => {
                let failover = section::<weighted_failover::Raw>(&[(key, value)])?;
                self.enable_weighted_failover = Some(failover.enabled);
            }
            "enable_tag_filtering" => {
                let parsed = section::<tag_routing::Raw>(&[(key, value)])?.enable_tag_filtering;
                self.enable_tag_filtering = Some(parsed.unwrap_or(false));
            }
            "tag_routing_prefix" => {
                let parsed = section::<tag_routing::Raw>(&[(key, value)])?.tag_routing_prefix;
                self.tag_routing_prefix = Some(parsed.unwrap_or_default());
            }
            _ => {}
        }
        Ok(())
    }

    // _get_non_stream_timeout falls back to self.timeout, and setattr leaves request_timeout and the stream timeouts as they were
    #[must_use]
    pub fn router_timeouts(&self, startup: RouterTimeouts) -> RouterTimeouts {
        RouterTimeouts {
            timeout: self.timeout.unwrap_or(startup.timeout),
            explicitly_set: self.timeout.is_some() || startup.explicitly_set,
            stream_timeout: startup.stream_timeout,
            request_timeout: startup.request_timeout,
            default_stream_timeout: startup.default_stream_timeout,
        }
    }

    // _time_to_sleep_before_retry hands self.retry_after to the backoff as its floor
    #[must_use]
    pub fn backoff(&self, startup: BackoffSettings) -> BackoffSettings {
        BackoffSettings {
            initial_retry_delay: startup.initial_retry_delay,
            max_retry_delay: startup.max_retry_delay,
            jitter: startup.jitter,
            min_timeout: self.retry_after.unwrap_or(startup.min_timeout),
        }
    }

    // the retry loop reads self.retry_policy and self.model_group_retry_policy on every failed attempt
    #[must_use]
    pub fn retry_policies(&self, startup: &RetryPolicies) -> RetryPolicies {
        RetryPolicies {
            global: self
                .retry_policy
                .as_ref()
                .or(startup.global.as_ref())
                .cloned(),
            model_group: self
                .model_group_retry_policy
                .as_ref()
                .unwrap_or(&startup.model_group)
                .clone(),
        }
    }
}

// Live integer settings take int_setting's 64-bit value and report what arrived instead.
fn integer_value(value: &JsonValue) -> Result<i64, AppliedValueError> {
    value
        .as_i64()
        .ok_or_else(|| AppliedValueError::NotAnInteger {
            value: value.clone(),
        })
}

// Timeouts and retry delays accept any JSON number, including an integer written as a float.
fn number_value(value: &JsonValue) -> Result<f64, AppliedValueError> {
    value.as_f64().ok_or_else(|| AppliedValueError::NotANumber {
        value: value.clone(),
    })
}

// RetryPolicy(**value) over the stored fields; setattr(None) leaves no policy, and a policy without counts selects none
fn retry_policy(value: &JsonValue) -> Result<RetryPolicy, AppliedValueError> {
    let raw = serde_json::from_value::<Option<RawPolicy>>(value.clone())?;
    let Some(policy) = raw else {
        return Ok(RetryPolicy::default());
    };
    let environment = BTreeMap::<String, String>::new();
    let settings = policy.resolve("router_settings.retry_policy", &environment)?;
    Ok(RetryPolicy::from(&settings))
}

// setattr stores the dict as given and the retry loop builds RetryPolicy(**policy) from each group's entry
fn group_retry_policies(
    value: &JsonValue,
) -> Result<BTreeMap<String, RetryPolicy>, AppliedValueError> {
    let raw = serde_json::from_value::<Option<BTreeMap<String, RawPolicy>>>(value.clone())?;
    let environment = BTreeMap::<String, String>::new();
    let resolved = group_policies(raw, &environment)?;
    Ok(resolved
        .into_iter()
        .map(|(group, policy)| (group, RetryPolicy::from(&policy)))
        .collect())
}

// setattr(None) leaves the router no chain, which the section loads as an empty list
fn chain_entries(value: &JsonValue) -> Result<Vec<FallbackChainEntry>, AppliedValueError> {
    serde_json::from_value::<Option<Vec<FallbackChainEntry>>>(value.clone())
        .map(Option::unwrap_or_default)
        .map_err(AppliedValueError::Shape)
}

// the list as the deployment_affinity section loads it; a null leaves the checks alone and an unknown name registers nothing
fn pre_call_checks(
    value: &JsonValue,
) -> Result<Option<Vec<OptionalPreCallCheck>>, AppliedValueError> {
    Ok(serde_json::from_value::<CheckNames>(value.clone())?
        .as_deref()
        .map(OptionalPreCallCheck::listed))
}

// Saved values take the same typed path as their entries under router_settings at startup.
fn section<S>(entries: &[(&str, &JsonValue)]) -> Result<S::Settings, AppliedValueError>
where
    S: Section,
{
    let entry = JsonValue::from_iter(entries.iter().map(|&(key, value)| (key, value.clone())));
    let root = JsonValue::from_iter(once(("router_settings", entry)));
    let raw = serde_json::from_value::<S>(root)?;
    Ok(raw.convert(&BTreeMap::<String, String>::new())?)
}

// read from the stored values alone, so a router the sync rebuilds gets the same strategy on the next publish
fn applied_strategy(
    values: &BTreeMap<String, JsonValue>,
) -> Result<Option<AppliedStrategy>, StrategyDispatchError> {
    let strategy = match values.get(ROUTING_STRATEGY) {
        None | Some(JsonValue::Null) => return Ok(None),
        Some(JsonValue::String(name)) => RoutingStrategy::parse(name)?,
        Some(other) => return Err(StrategyDispatchError::NotAName(other.clone())),
    };
    let raw = values.get(ROUTING_ARGS).unwrap_or(&JsonValue::Null);
    let args = selector_args(strategy, raw).map_err(Box::new)?;
    Ok(Some(AppliedStrategy { strategy, args }))
}

fn selector_args(
    strategy: RoutingStrategy,
    raw: &JsonValue,
) -> Result<Option<SelectorArgs>, AppliedValueError> {
    let name = JsonValue::String(strategy.wire_name().to_owned());
    let entries = &[(ROUTING_STRATEGY, &name), (ROUTING_ARGS, raw)];
    match strategy {
        RoutingStrategy::UsageBasedRouting => {
            let ttl = section::<usage_routing::Raw>(entries)?.ttl_seconds;
            Ok(ttl.map(|ttl_seconds| SelectorArgs::Usage(UsageArgs { ttl_seconds })))
        }
        RoutingStrategy::UsageBasedRoutingV2 => {
            // RawNumber falls back to a float above i64::MAX and can round u64::MAX out of range.
            let ttl = match raw.get("ttl").and_then(JsonValue::as_u64) {
                Some(seconds) => seconds,
                None => section::<usage_v2_accounting::Raw>(entries)?.ttl.as_secs(),
            };
            // a window past i64::MAX seconds never ends either way
            let ttl_seconds = i64::try_from(ttl).unwrap_or(i64::MAX);
            Ok(Some(SelectorArgs::Usage(UsageArgs { ttl_seconds })))
        }
        RoutingStrategy::LatencyBasedRouting => latency_args(entries).map(Some),
        RoutingStrategy::SimpleShuffle
        | RoutingStrategy::Lar1
        | RoutingStrategy::LeastBusy
        | RoutingStrategy::CostBasedRouting
        | RoutingStrategy::ProviderBudgetRouting => Ok(None),
    }
}

fn latency_args(entries: &[(&str, &JsonValue)]) -> Result<SelectorArgs, AppliedValueError> {
    let parsed = section::<latency_observations::Raw>(entries)?;
    let defaults = LatencyArgs::default();
    let max_latency_list_size = match parsed.max_latency_list_size {
        None => defaults.max_latency_list_size,
        Some(size) => u32::try_from(size).map_err(|_out_of_range| ConfigError::InvalidScalar {
            path: "router_settings.routing_strategy_args.max_latency_list_size".to_owned(),
            value: false,
        })?,
    };
    Ok(SelectorArgs::Latency(LatencyArgs {
        ttl_seconds: parsed.ttl_seconds.unwrap_or(defaults.ttl_seconds),
        lowest_latency_buffer: parsed
            .lowest_latency_buffer
            .unwrap_or(defaults.lowest_latency_buffer),
        max_latency_list_size,
        ttft_percentile: parsed.ttft_percentile,
    }))
}
