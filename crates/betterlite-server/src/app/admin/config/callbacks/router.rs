use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};

use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_router::retry_policy::policy::RetryPolicy;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::router_runtime_settings::{RouterRuntimeSettings, SettingsView};
use betterlite_server_ops::callback_config::ports::RouterSettingsReader;
use betterlite_server_ops::config_update::routing_group::RoutingGroupEntry;
use serde::Serialize;

use crate::router_settings::view::current_values;
use crate::router_views::RouterViews;
use crate::routing::latency_observations::latency_settings;
use crate::state::ServerState;

pub(super) struct LiveSettings {
    routers: Arc<RouterViews>,
    overlay: Arc<dyn ConfigOverlayPort>,
    defaults: BTreeMap<String, JsonValue>,
    latency: BTreeMap<String, JsonValue>,
    resolved: RwLock<BTreeMap<String, JsonValue>>,
}

impl From<&ServerState> for LiveSettings {
    fn from(state: &ServerState) -> Self {
        Self {
            routers: Arc::clone(&state.shared.router_views),
            overlay: Arc::clone(&state.shared.config_sync.config_overlay),
            defaults: startup_values(&state.config),
            latency: latency_arguments(&state.config),
            resolved: RwLock::default(),
        }
    }
}

// The callback handler reloads the overlay immediately before its synchronous router read.
#[async_trait]
impl ConfigOverlayPort for LiveSettings {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        let config = self.overlay.reload_config().await?;
        let mut settings = BTreeMap::new();
        if let Some(JsonValue::Object(section)) = config.values.get("router_settings") {
            settings.extend(
                section
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
        }
        *self
            .resolved
            .write()
            .unwrap_or_else(PoisonError::into_inner) = settings;
        Ok(config)
    }

    async fn serve_pass_through_endpoints(
        &self,
        db_endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        self.overlay
            .serve_pass_through_endpoints(db_endpoints)
            .await
    }
}

impl RouterSettingsReader for LiveSettings {
    fn get_settings(&self) -> BTreeMap<String, JsonValue> {
        let Some(current) = self.routers.current() else {
            return BTreeMap::new();
        };
        let mut settings = self.defaults.clone();
        settings.extend(
            self.resolved
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        );
        let routing_groups_input = settings.remove("routing_groups");
        let mut latency = self.latency.clone();
        if let Some(JsonValue::Object(arguments)) = settings.get("routing_strategy_args") {
            for (name, value) in &mut latency {
                if let Some(argument) = arguments.get(name) {
                    *value = argument.clone();
                }
            }
        }
        let view = SettingsView {
            routing_groups: group_view(routing_groups_input.as_ref()),
            latency_routing_args: Some(encoded(&latency).to_string()),
        };
        let runtime = RouterRuntimeSettings {
            values: settings,
            routing_groups_input,
        };
        let mut values = runtime.get_settings(&view);
        overlay(&mut values, &current.router.applied_settings());
        values
    }
}

// Router.get_settings keeps null strategy arguments and omits only unset model priorities.
fn group_view(input: Option<&JsonValue>) -> Vec<JsonValue> {
    let Some(JsonValue::Array(groups)) = input else {
        return Vec::new();
    };
    let mut view = Vec::with_capacity(groups.len());
    for group in groups {
        let entry = match serde_json::from_value::<RoutingGroupEntry>(group.clone()) {
            Ok(valid) => valid,
            Err(error) => {
                tracing::warn!(%error, "could not read router groups");
                return Vec::new();
            }
        };
        let mut value = encoded(&entry);
        if let JsonValue::Object(fields) = &mut value {
            fields
                .entry("routing_strategy_args")
                .or_insert(JsonValue::Null);
        }
        view.push(value);
    }
    view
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
    values.insert("model_group_retry_policy".to_owned(), encoded(&per_group));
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
fn latency_arguments(config: &Config) -> BTreeMap<String, JsonValue> {
    let args = latency_settings(&config.sections.latency_observations);
    BTreeMap::from(
        [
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
        ]
        .map(|(key, value)| (key.to_owned(), value)),
    )
}
