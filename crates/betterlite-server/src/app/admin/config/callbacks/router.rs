use std::collections::BTreeMap;
use std::sync::Arc;

use super::super::Projection;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_router::retry_policy::policy::RetryPolicy;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::router_runtime_settings::{RouterRuntimeSettings, SettingsView};
use betterlite_server_ops::callback_config::ports::RouterSettingsReader;
use betterlite_server_ops::config_update::routing_group::RoutingGroupEntry;
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;

use crate::router_settings::view::current_values;
use crate::router_views::RouterViews;
use crate::routing::latency_observations::latency_settings;
use crate::state::ServerState;

pub(super) struct LiveSettings {
    routers: Arc<RouterViews>,
    deployments: Arc<dyn DeploymentSyncPort>,
    defaults: BTreeMap<String, JsonValue>,
    latency: BTreeMap<String, JsonValue>,
}

impl From<&ServerState> for LiveSettings {
    fn from(state: &ServerState) -> Self {
        Self {
            routers: Arc::clone(&state.shared.router_views),
            deployments: Arc::clone(&state.shared.model_sync.deployment_sync),
            defaults: startup_values(&state.config),
            latency: latency_arguments(&state.config),
        }
    }
}

impl RouterSettingsReader for LiveSettings {
    fn get_settings(&self) -> BTreeMap<String, JsonValue> {
        let Some(current) = self.routers.current() else {
            return BTreeMap::new();
        };
        let mut settings = Projection(self.defaults.clone());
        let mut routing_groups_input = settings.0.remove("routing_groups");
        if let Some(published) = self.deployments.router_settings() {
            settings.0.extend(published.values);
            routing_groups_input = published.routing_groups_input.or(routing_groups_input);
        } else {
            overlay(&mut settings, &current.router.applied_settings());
        }
        let mut latency = self.latency.clone();
        if let Some(JsonValue::Object(arguments)) = settings.0.get("routing_strategy_args") {
            for (name, value) in &mut latency {
                if let Some(argument) = arguments.get(name) {
                    *value = argument.clone();
                }
            }
        }
        let view = SettingsView {
            routing_groups: group_view(routing_groups_input.as_ref()),
            latency_routing_args: serde_json::to_string(&latency).ok(),
        };
        let runtime = RouterRuntimeSettings {
            values: settings.0,
            routing_groups_input,
        };
        runtime.get_settings(&view)
    }
}

// Router.get_settings keeps null strategy arguments and omits only unset model priorities.
fn group_view(input: Option<&JsonValue>) -> Vec<JsonValue> {
    let Some(JsonValue::Array(groups)) = input else {
        return Vec::new();
    };
    let mut view = Vec::with_capacity(groups.len());
    for group in groups {
        let mut value = match serde_json::from_value::<RoutingGroupEntry>(group.clone())
            .and_then(serde_json::to_value)
        {
            Ok(valid) => valid,
            Err(error) => {
                tracing::warn!(%error, "could not read router groups");
                return Vec::new();
            }
        };
        if let JsonValue::Object(fields) = &mut value {
            fields
                .entry("routing_strategy_args")
                .or_insert(JsonValue::Null);
        }
        view.push(value);
    }
    view
}

fn overlay(values: &mut Projection, current: &AppliedSettings) {
    values.optional("allowed_fails", current.allowed_fails);
    values.optional("cooldown_time", current.cooldown_time);
    values.optional("num_retries", current.num_retries);
    values.optional("timeout", current.timeout.map(|time| time.0));
    values.optional("retry_after", current.retry_after);
    values.optional("fallbacks", current.fallbacks.as_ref());
    values.optional(
        "context_window_fallbacks",
        current.context_window_fallbacks.as_ref(),
    );
    values.optional("retry_policy", current.retry_policy.as_ref());
    values.optional(
        "model_group_retry_policy",
        current.model_group_retry_policy.as_ref(),
    );
}

fn startup_values(config: &Config) -> BTreeMap<String, JsonValue> {
    let sections = &config.sections;
    let tags = &sections.tag_routing;
    let mut values = Projection(current_values(config));
    let policies = &sections.retry_policy.model_group_retry_policy;
    let per_group = policies
        .iter()
        .map(|(name, policy)| (name, RetryPolicy::from(policy)))
        .collect::<BTreeMap<_, _>>();
    values.set("model_group_retry_policy", per_group);
    values.set(
        "enable_weighted_failover",
        sections.weighted_failover.enabled,
    );
    values.set(
        "enable_tag_filtering",
        tags.enable_tag_filtering.unwrap_or(false),
    );
    values.set(
        "tag_routing_prefix",
        tags.tag_routing_prefix.as_deref().unwrap_or_default(),
    );
    values.0
}

// get_settings exposes the latency logger's resolved arguments as a JSON string.
fn latency_arguments(config: &Config) -> BTreeMap<String, JsonValue> {
    let args = latency_settings(&config.sections.latency_observations);
    let mut values = Projection::default();
    values.set("ttl", args.ttl_seconds);
    values.set("lowest_latency_buffer", args.lowest_latency_buffer);
    values.set("max_latency_list_size", args.max_latency_list_size);
    values.set("ttft_percentile", args.ttft_percentile);
    values.0
}
