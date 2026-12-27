use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_router::retry_policy::policy::RetryPolicy;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::router_runtime_settings::{RouterRuntimeSettings, SettingsView};
use betterlite_server_ops::callback_config::ports::RouterSettingsReader;
use serde::Serialize;

use crate::router_settings::view::current_values;
use crate::router_views::RouterViews;
use crate::routing::latency_observations::latency_settings;
use crate::state::ServerState;

pub(super) struct LiveSettings {
    routers: Arc<RouterViews>,
    initial: RouterRuntimeSettings,
    view: SettingsView,
}

impl From<&ServerState> for LiveSettings {
    fn from(state: &ServerState) -> Self {
        let mut values = startup_values(&state.config);
        let groups = values.remove("routing_groups");
        let view = SettingsView {
            routing_groups: groups
                .as_ref()
                .and_then(JsonValue::as_array)
                .cloned()
                .unwrap_or_default(),
            latency_routing_args: Some(latency_arguments(&state.config)),
        };
        Self {
            routers: Arc::clone(&state.shared.router_views),
            initial: RouterRuntimeSettings {
                values,
                routing_groups_input: groups,
            },
            view,
        }
    }
}

impl RouterSettingsReader for LiveSettings {
    fn get_settings(&self) -> BTreeMap<String, JsonValue> {
        let Some(current) = self.routers.current() else {
            return BTreeMap::new();
        };
        let mut values = self.initial.get_settings(&self.view);
        overlay(&mut values, &current.router.applied_settings());
        values
    }
}

fn overlay(values: &mut BTreeMap<String, JsonValue>, current: &AppliedSettings) {
    let changes = [
        ("allowed_fails", current.allowed_fails.map(JsonValue::from)),
        (
            "cooldown_time",
            current.cooldown_time.map(|time| JsonValue::from(time.0)),
        ),
        ("num_retries", current.num_retries.map(JsonValue::from)),
        (
            "timeout",
            current.timeout.map(|time| JsonValue::from(time.0)),
        ),
        ("retry_after", current.retry_after.map(JsonValue::from)),
        ("fallbacks", current.fallbacks.as_ref().map(encoded)),
        (
            "context_window_fallbacks",
            current.context_window_fallbacks.as_ref().map(encoded),
        ),
        ("retry_policy", current.retry_policy.as_ref().map(encoded)),
        (
            "model_group_retry_policy",
            current.model_group_retry_policy.as_ref().map(encoded),
        ),
    ];
    values.extend(
        changes
            .into_iter()
            .filter_map(|(name, value)| value.map(|item| (name.to_owned(), item))),
    );
}

fn encoded<T: Serialize>(settings: &T) -> JsonValue {
    serde_json::to_value(settings).unwrap_or_else(|error| {
        tracing::warn!(%error, "could not encode a router setting");
        JsonValue::Null
    })
}

fn startup_values(config: &Config) -> BTreeMap<String, JsonValue> {
    let sections = &config.sections;
    let tags = &sections.tag_routing;
    let mut values = current_values(config);
    let policies = &sections.retry_policy.model_group_retry_policy;
    let per_group = policies
        .iter()
        .map(|(name, policy)| (name, RetryPolicy::from(policy)))
        .collect::<BTreeMap<_, _>>();
    values.insert(
        "model_group_retry_policy".to_owned(),
        encoded(&(!per_group.is_empty()).then_some(per_group)),
    );
    values.insert(
        "enable_weighted_failover".to_owned(),
        JsonValue::Bool(sections.weighted_failover.enabled),
    );
    values.insert(
        "enable_tag_filtering".to_owned(),
        JsonValue::Bool(tags.enable_tag_filtering.unwrap_or(false)),
    );
    values.insert(
        "tag_routing_prefix".to_owned(),
        JsonValue::from(tags.tag_routing_prefix.as_deref().unwrap_or_default()),
    );
    values
}

// get_settings exposes the latency logger's resolved arguments as a JSON string.
fn latency_arguments(config: &Config) -> String {
    let args = latency_settings(&config.sections.latency_observations);
    let fields = BTreeMap::from([
        ("ttl", JsonValue::from(args.ttl_seconds)),
        (
            "lowest_latency_buffer",
            JsonValue::from(args.lowest_latency_buffer),
        ),
        (
            "max_latency_list_size",
            JsonValue::from(args.max_latency_list_size),
        ),
        ("ttft_percentile", JsonValue::from(args.ttft_percentile)),
    ]);
    encoded(&fields).to_string()
}
