use std::collections::BTreeMap;
use std::iter::once;
use std::sync::Arc;

use betterlite_config::sections::deployment_affinity::CheckNames;
use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_config::sections::fallback_plans::one_group_entries;
use betterlite_config::sections::retry_policy::{RawPolicy, group_policies};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::{Section, deployment_catalog, tag_routing, weighted_failover};
use indexmap::IndexMap;

mod arguments;

use crate::cooldown_decisions::failure::Seconds;
use crate::lar1_routing::thresholds::Thresholds;
use crate::retry_policy::backoff::BackoffSettings;
use crate::retry_policy::policy::{RetryPolicies, RetryPolicy};
use crate::router_runtime_settings::error::{AppliedValueError, RouterSettingsError};
use crate::routing_timeouts::plan::RouterTimeouts;
use crate::routing_timeouts::seconds::Seconds as TimeoutSeconds;
use crate::static_eligibility::optional::OptionalPreCallCheck;
use crate::strategy_dispatch::args::SelectorArgs;
use crate::strategy_dispatch::strategy::RoutingStrategy;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AppliedStrategy {
    pub strategy: RoutingStrategy,
    pub args: SelectorArgs,
    pub thresholds: Thresholds,
}

// The Router attributes update_settings replaces with setattr and the router reads again on its next call; None keeps the startup value
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppliedSettings {
    pub strategy: Option<AppliedStrategy>,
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
}

// The applied values of the router a reader serves, taken again on every decision
pub trait AppliedSource: Send + Sync {
    fn applied(&self) -> Arc<AppliedSettings>;
}

impl AppliedSettings {
    // the values RouterRuntimeSettings stored, int_setting's integers among them, each parsed the way the config section parses it
    pub fn from_values(values: &BTreeMap<String, JsonValue>) -> Result<Self, RouterSettingsError> {
        let mut applied = Self::default();
        if let Some(value) = values.get("routing_strategy") {
            let name = match value {
                JsonValue::Null => RoutingStrategy::SimpleShuffle.wire_name(),
                JsonValue::String(text) => text.as_str(),
                JsonValue::Array(_)
                | JsonValue::Number(_)
                | JsonValue::Bool(_)
                | JsonValue::Object(_) => {
                    return Err(RouterSettingsError::Target {
                        name: "routing_strategy".to_owned(),
                        message: "expected a strategy name".to_owned(),
                    });
                }
            };
            let parsed =
                RoutingStrategy::parse(name).map_err(|error| RouterSettingsError::Target {
                    name: "routing_strategy".to_owned(),
                    message: error.to_string(),
                })?;
            let args = values
                .get("routing_strategy_args")
                .unwrap_or(&JsonValue::Null);
            applied.strategy = Some(AppliedStrategy::decode(parsed, args)?);
        }
        for (key, value) in values {
            applied
                .apply(key, value)
                .map_err(|error| RouterSettingsError::Target {
                    name: key.clone(),
                    message: error.to_string(),
                })?;
        }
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
                let aliases = section::<deployment_catalog::Raw>(key, value)?;
                self.model_group_alias = Some(aliases.model_group_alias);
            }
            "enable_weighted_failover" => {
                let failover = section::<weighted_failover::Raw>(key, value)?;
                self.enable_weighted_failover = Some(failover.enabled);
            }
            "enable_tag_filtering" => {
                let parsed = section::<tag_routing::Raw>(key, value)?.enable_tag_filtering;
                self.enable_tag_filtering = Some(parsed.unwrap_or(false));
            }
            "tag_routing_prefix" => {
                let parsed = section::<tag_routing::Raw>(key, value)?.tag_routing_prefix;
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

// A single saved value takes the same typed path as its entry under router_settings at startup.
fn section<S>(key: &str, value: &JsonValue) -> Result<S::Settings, AppliedValueError>
where
    S: Section,
{
    let entry = JsonValue::from_iter(once((key, value.clone())));
    let root = JsonValue::from_iter(once(("router_settings", entry)));
    let raw = serde_json::from_value::<S>(root)?;
    Ok(raw.convert(&BTreeMap::<String, String>::new())?)
}
