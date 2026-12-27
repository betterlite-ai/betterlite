mod callbacks;
mod persistence;
pub(crate) mod settings;
mod tests;

use std::sync::Arc;

use axum::{Router, extract::Request};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::auth_headers::Settings as AuthHeaderSettings;
use betterlite_config::sections::{includes::ConfigMap, settings::JsonValue};
use betterlite_db::table_ops::{ConfigParamInvalidator, InvalidateFuture};
use betterlite_server_ops::callback_config;
use betterlite_server_ops::config_param_cache::ConfigParamCache;
use betterlite_server_ops::config_param_cache::store::ConfigParamCacheInvalidator;
use betterlite_server_ops::config_update::store::{ConfigUpdateStore, PostgresConfigUpdateStore};
use betterlite_server_ops::config_update::{self, ConfigUpdateState};
use betterlite_server_ops::plugin_routes;
use betterlite_server_ops::plugin_routes::headers::KeyHeaderName;
use betterlite_server_ops::plugin_routes::proxy::PluginState;
use serde::Serialize;
use tower::ServiceBuilder;

use crate::admin_settings_views::{
    self, ALERTING_SETTINGS_PATH, AdminSettingsState, MODEL_SETTINGS_PATH,
};
use crate::config_fields;
use crate::config_fields::ports::ConfigFieldRows;
use crate::config_fields::rows::{RedisParamChangePublisher, TableConfigFieldRows};
use crate::proxy_logging::state::ProxyLogging;
use crate::routes::with_request_timeout;
use crate::state::ServerState;
use crate::state::auth_request_policy::RunningSettings;
use crate::state::shared::Shared;

// Paths admitted by the config area. The plugin proxy's empty path has its own pattern.
pub(crate) const PATHS: [&str; 47] = [
    "/get/internal_user_settings",
    "/update/internal_user_settings",
    "/get/default_team_settings",
    "/update/default_team_settings",
    "/get/mcp_semantic_filter_settings",
    "/update/mcp_semantic_filter_settings",
    "/get/websearch_interception_settings",
    "/update/websearch_interception_settings",
    "/get/mcp_tool_search_settings",
    "/update/mcp_tool_search_settings",
    "/get/allowed_ips",
    "/add/allowed_ip",
    "/delete/allowed_ip",
    "/update/ui_settings",
    "/get/sso_settings",
    "/update/sso_settings",
    "/update/ui_theme_settings",
    "/upload/logo",
    "/get/user_banner",
    "/update/user_banner",
    "/callbacks/list",
    "/callbacks/configs",
    "/config_overrides/hashicorp_vault",
    "/config_overrides/hashicorp_vault/test_connection",
    "/config_overrides/cyberark",
    "/config_overrides/cyberark/test_connection",
    "/coordination_redis/settings",
    "/coordination_redis/settings/test",
    "/config/cost_discount_config",
    "/config/cost_margin_config",
    "/config/block_requests_for_models_without_pricing",
    "/cost/predict-cache",
    "/cost_optimization/prompt_caching/requests",
    MODEL_SETTINGS_PATH,
    ALERTING_SETTINGS_PATH,
    "/config/update",
    "/config/callback/delete",
    "/get/config/callbacks",
    "/config/yaml",
    "/config/field/update",
    "/config/field/info",
    "/config/list",
    "/config/field/delete",
    "/api/plugins",
    "/api/plugins/auth-token",
    "/plugin-proxy/{plugin_name}/",
    "/plugin-proxy/{plugin_name}/{path:path}",
];

fn encoded<T: Serialize>(settings: T) -> JsonValue {
    serde_json::to_value(settings).unwrap_or_else(|error| {
        tracing::warn!(%error, "could not encode a setting");
        JsonValue::Null
    })
}

#[derive(Default)]
struct Projection(ConfigMap);

impl Projection {
    fn set<T: Serialize>(&mut self, name: &str, value: T) {
        self.0.insert(name.to_owned(), encoded(value));
    }

    fn optional<T: Serialize>(&mut self, name: &str, value: Option<T>) {
        if let Some(field) = value {
            self.set(name, field);
        }
    }
}

// invalidate_config_param over the lifespan's litellm_config_cache and its Redis publish, owned so the update store can keep it
struct ConfigCacheInvalidator {
    cache: Arc<DualCache<LocalMemoryOps>>,
    ttl_seconds: f64,
    publisher: RedisParamChangePublisher,
}

impl From<&Shared> for ConfigCacheInvalidator {
    fn from(shared: &Shared) -> Self {
        let sync = &shared.config_sync;
        Self {
            cache: Arc::clone(&sync.config_cache),
            ttl_seconds: sync.config_ttl_seconds,
            publisher: RedisParamChangePublisher {
                cache: shared.redis.usage.clone(),
            },
        }
    }
}

impl ConfigParamInvalidator for ConfigCacheInvalidator {
    fn invalidate_param<'call>(&'call self, param_name: &'call str) -> InvalidateFuture<'call> {
        Box::pin(async move {
            let cache = ConfigParamCache {
                cache: self.cache.as_ref(),
                ttl_seconds: self.ttl_seconds,
            };
            let invalidator = ConfigParamCacheInvalidator {
                cache: &cache,
                publisher: &self.publisher,
            };
            invalidator.invalidate_param(param_name).await;
        })
    }
}

// the header the auth stage takes the key from, so the plugin proxy strips that same header before it forwards
struct AuthKeyHeader {
    settings: Arc<AuthHeaderSettings>,
}

impl KeyHeaderName for AuthKeyHeader {
    fn litellm_key_header_name(&self) -> Option<String> {
        self.settings.custom_key_header_name.clone()
    }
}

impl KeyHeaderName for RunningSettings {
    fn litellm_key_header_name(&self) -> Option<String> {
        self.general()
            .get("litellm_key_header_name")?
            .as_str()
            .map(str::to_owned)
    }
}

// The auth stage still accepts its startup header. Strip the current credential as well.
fn plugin_router(plugins: PluginState, policy: &Arc<RunningSettings>) -> Router {
    let live = Arc::clone(policy);
    plugin_routes::router::router(plugins).layer(ServiceBuilder::new().map_request(
        move |mut request: Request| {
            if let Some(header) = live.litellm_key_header_name() {
                request.headers_mut().remove(header.as_str());
            }
            request
        },
    ))
}

// update_config writes through prisma_client, records through the one audit pipeline and ends with add_deployment
fn update_state(shared: &Shared) -> ConfigUpdateState {
    let sync = &shared.config_sync;
    let database = shared
        .routed_db
        .as_ref()
        .map(|stores| -> Arc<dyn ConfigUpdateStore> {
            Arc::new(PostgresConfigUpdateStore {
                store: Arc::clone(&stores.writer),
                cipher: Arc::clone(&sync.cipher),
                invalidator: Arc::new(ConfigCacheInvalidator::from(shared)),
            })
        });
    ConfigUpdateState {
        config: Arc::clone(&shared.proxy_config),
        database,
        audit: Arc::clone(&shared.audit.sink),
        deployments: Arc::clone(&shared.model_sync.deployment_sync),
        spawner: Arc::clone(&shared.audit.spawner),
    }
}

pub(crate) fn mount_config(router: Router, state: &Arc<ServerState>) -> Router {
    let shared = &state.shared;
    // the field routes hold the registry /api/plugins lists, so a saved general_settings.plugins shows on the next list
    let fields = persistence::fields(state);
    let key_header = AuthKeyHeader {
        settings: Arc::clone(&state.auth_headers.settings),
    };
    let plugins = PluginState::production(
        Arc::clone(&shared.plugins),
        &shared.environment,
        Some(Arc::new(key_header)),
    );
    // the config file as loaded, the LiteLLM_Config rows behind prisma_client and the live Slack alerting arguments
    let views = AdminSettingsState {
        config: Arc::clone(&shared.proxy_config),
        database: shared
            .routed_db
            .clone()
            .map(|stores| -> Arc<dyn ConfigFieldRows> {
                Arc::new(TableConfigFieldRows { stores })
            }),
        alerting: Arc::<ProxyLogging>::clone(&shared.proxy_logging),
    };
    settings::mount_keyed(router, state)
        .merge(admin_settings_views::routes(views))
        .merge(config_update::routes(update_state(shared)))
        .merge(config_fields::routes(
            fields,
            Arc::clone(&shared.config_sync.config_overlay),
        ))
        .merge(with_request_timeout(callback_config::routes(
            callbacks::settings(state),
            Arc::clone(&shared.model_sync.deployment_sync),
        )))
        .merge(plugin_router(plugins, &shared.config_sync.policy))
}
