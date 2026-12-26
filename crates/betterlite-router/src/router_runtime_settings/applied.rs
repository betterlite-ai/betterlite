use std::collections::BTreeMap;
use std::iter;
use std::sync::Arc;

use betterlite_config::sections::deployment_affinity::CheckNames;
use betterlite_config::sections::deployment_catalog::{self, GroupAlias};
use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_config::sections::fallback_plans::one_group_entries;
use betterlite_config::sections::retry_policy::{RawPolicy, group_policies};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::{Section, tag_routing, weighted_failover};
use indexmap::IndexMap;

use crate::cooldown_decisions::failure::Seconds;
use crate::retry_policy::backoff::BackoffSettings;
use crate::retry_policy::policy::{RetryPolicies, RetryPolicy};
use crate::router_runtime_settings::error::{AppliedValueError, RouterSettingsError};
use crate::routing_timeouts::plan::RouterTimeouts;
use crate::routing_timeouts::seconds::Seconds as TimeoutSeconds;
use crate::static_eligibility::optional::OptionalPreCallCheck;
use crate::tag_routing::service::TagPolicy;

// The Router attributes update_settings replaces with setattr and the router reads again on its next call; None keeps the startup value
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppliedSettings {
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
    // the alias table _get_model_from_alias reads; the router swaps its indexes to it once a pass stores one
    pub model_group_alias: Option<IndexMap<String, GroupAlias>>,
    pub enable_weighted_failover: Option<bool>,
    pub enable_tag_filtering: Option<bool>,
    pub tag_routing_prefix: Option<String>,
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
        applied.apply_lookups(values)?;
        Ok(applied)
    }

    fn apply(&mut self, key: &str, value: &JsonValue) -> Result<(), AppliedValueError> {
        let not_integer = || AppliedValueError::NotAnInteger {
            value: value.clone(),
        };
        let not_number = || AppliedValueError::NotANumber {
            value: value.clone(),
        };
        match key {
            "allowed_fails" => {
                let fails = value.as_i64().ok_or_else(not_integer)?;
                // the decision cools once fails > allowed_fails, so a negative count acts as 0 and no counter gets past u32
                self.allowed_fails = Some(u32::try_from(fails.max(0_i64)).unwrap_or(u32::MAX));
            }
            "cooldown_time" => {
                self.cooldown_time = Some(Seconds(value.as_f64().ok_or_else(not_number)?));
            }
            "num_retries" => self.num_retries = Some(value.as_i64().ok_or_else(not_integer)?),
            "timeout" => {
                let seconds = value.as_f64().ok_or_else(not_number)?;
                self.timeout = Some(TimeoutSeconds::new(key, seconds)?);
            }
            "retry_after" => self.retry_after = Some(value.as_f64().ok_or_else(not_number)?),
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
            // the strategy and routing group keys rebuild router structures their own tasks own, apply_lookups reads the alias and tag keys, and nothing reads max_retries
            _ => {}
        }
        Ok(())
    }

    // the alias, weighted failover and tag filter keys, each parsed by the section the config load reads it with
    fn apply_lookups(
        &mut self,
        values: &BTreeMap<String, JsonValue>,
    ) -> Result<(), RouterSettingsError> {
        if let Some(aliases) = section::<deployment_catalog::Raw>(values, "model_group_alias")? {
            self.model_group_alias = Some(aliases.model_group_alias);
        }
        if let Some(failover) =
            section::<weighted_failover::Raw>(values, "enable_weighted_failover")?
        {
            self.enable_weighted_failover = Some(failover.enabled);
        }
        // setattr(None) leaves the flag falsy, and the filter runs only for a literal True
        if let Some(tags) = section::<tag_routing::Raw>(values, "enable_tag_filtering")? {
            self.enable_tag_filtering = Some(tags.enable_tag_filtering == Some(true));
        }
        // the filter strips tag_routing_prefix or "", so a null prefix strips nothing
        if let Some(tags) = section::<tag_routing::Raw>(values, "tag_routing_prefix")? {
            self.tag_routing_prefix = Some(tags.tag_routing_prefix.unwrap_or_default());
        }
        Ok(())
    }

    // get_deployments_for_tag reads enable_tag_filtering and tag_routing_prefix from the router on every call
    #[must_use]
    pub fn tag_policy(&self, startup: &TagPolicy) -> TagPolicy {
        TagPolicy {
            enable_tag_filtering: self.enable_tag_filtering.or(startup.enable_tag_filtering),
            match_any: startup.match_any,
            routing_prefix: self
                .tag_routing_prefix
                .clone()
                .unwrap_or_else(|| startup.routing_prefix.clone()),
        }
    }

    // _get_non_stream_timeout falls back to self.timeout, and setattr leaves request_timeout and the stream timeouts as they were
    #[must_use]
    pub fn router_timeouts(&self, startup: RouterTimeouts) -> RouterTimeouts {
        RouterTimeouts {
            timeout: self.timeout.unwrap_or(startup.timeout),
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

// one stored value through its section's router_settings view, so an update parses it as the config load does
fn section<R>(
    values: &BTreeMap<String, JsonValue>,
    key: &str,
) -> Result<Option<R::Settings>, RouterSettingsError>
where
    R: Section,
{
    let Some(value) = values.get(key) else {
        return Ok(None);
    };
    let router = iter::once((key.to_owned(), value.clone())).collect();
    let view = iter::once((String::from("router_settings"), JsonValue::Object(router))).collect();
    let environment = BTreeMap::<String, String>::new();
    let settings = serde_json::from_value::<R>(JsonValue::Object(view))
        .map_err(AppliedValueError::Shape)
        .and_then(|raw| raw.convert(&environment).map_err(AppliedValueError::Config));
    settings
        .map(Some)
        .map_err(|error| RouterSettingsError::Target {
            name: key.to_owned(),
            message: error.to_string(),
        })
}
