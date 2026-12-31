mod adapters;
mod tests;

use std::sync::Arc;

use axum::middleware::from_fn_with_state;
use axum::{Extension, Router};
use betterlite_db::health_check_rows::HealthCheckRows;
use betterlite_server_base::custom_url::CustomUrls;
use betterlite_server_ops::public_endpoints::blog_feed::local::BundledBlogPosts;
use betterlite_server_ops::public_endpoints::blog_feed::warnings::WarnLog;
use betterlite_server_ops::public_endpoints::blog_feed::{BlogFeed, SystemClock};
use betterlite_server_ops::public_endpoints::hub_surface::{HubSurface, hub_surface_routes};
use betterlite_server_ops::public_endpoints::model_hub::health::DatabaseHealthSnapshots;
use betterlite_server_ops::public_endpoints::model_hub::ports::HealthSnapshots;
use betterlite_server_ops::public_endpoints::model_hub::{
    ModelHubState, legacy_model_hub_routes, v1_model_hub_routes,
};
use betterlite_server_ops::public_endpoints::resource_hubs::plugin_table::{
    PluginTable, PostgresPluginTable,
};
use betterlite_server_ops::public_endpoints::resource_hubs::{
    ResourceHubsState, resource_hubs_routes,
};
use betterlite_server_ops::public_endpoints::router_presets::router_presets_routes;
use betterlite_server_ops::public_endpoints::router_presets::service::AutorouterPresetService;
use uuid::Uuid;

use self::adapters::{InstalledRouter, LiveCostMap, PublishedGroups, SavedLinks, configured_links};
use crate::app::agents::api::public_groups::PublicAgentGroups;
use crate::auth::auth_route_patterns::{self, AuthSettings};
use crate::routes::with_request_timeout;
use crate::state::ServerState;
use crate::state::shared::shared_stores;

// LiteLLM's public_endpoints and public_v1 routers: only the v1 model hub declares user_api_key_auth
pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    let hub = model_hub_state(state);
    let auth = AuthSettings {
        master_key: state.config.general_settings.master_key.clone(),
        routes: state.config.sections.auth_route_patterns.clone(),
    };
    // the admission table omits the public paths, so the v1 hub takes user_api_key_auth alone, like usage chat
    let keyed = v1_model_hub_routes(hub.clone())
        .route_layer(from_fn_with_state(auth, auth_route_patterns::stage))
        .layer(Extension(Arc::clone(state)));
    let presets = AutorouterPresetService::new(
        state.shared.http.clone(),
        state.config.sections.public_router_presets.clone(),
    );
    let unkeyed = hub_surface_routes(Arc::new(hub_surface(state)))
        .merge(router_presets_routes(Arc::new(presets)))
        .merge(legacy_model_hub_routes(hub))
        .merge(resource_hubs_routes(resource_hubs_state(state)));
    router.merge(with_request_timeout(unkeyed.merge(keyed)))
}

fn model_hub_state(state: &Arc<ServerState>) -> ModelHubState {
    let shared = &state.shared;
    let health = shared
        .db
        .as_deref()
        .map(|store| -> Arc<dyn HealthSnapshots> {
            Arc::new(DatabaseHealthSnapshots {
                rows: HealthCheckRows {
                    store: store.clone(),
                    new_id: Arc::new(|| Uuid::new_v4().to_string()),
                },
            })
        });
    ModelHubState {
        catalog: Arc::new(InstalledRouter {
            views: Arc::clone(&shared.router_views),
        }),
        public_model_groups: Arc::new(PublishedGroups {
            overrides: Arc::clone(&shared.config_sync.runtime_overrides),
            seed: state
                .config
                .sections
                .model_management
                .public_model_groups
                .clone(),
        }),
        health,
    }
}

fn hub_surface(state: &Arc<ServerState>) -> HubSurface {
    let discovery = &state.config.sections.public_discovery;
    let blog = BlogFeed::new(
        state.shared.http.clone(),
        discovery,
        Arc::new(SystemClock),
        Arc::new(BundledBlogPosts),
        Arc::new(WarnLog),
    );
    HubSurface {
        docs_title: discovery.docs_title.clone(),
        useful_links: Arc::new(SavedLinks {
            overrides: Arc::clone(&state.shared.config_sync.runtime_overrides),
            seed: configured_links(&discovery.public_model_groups_links),
        }),
        cost_map: Arc::new(LiveCostMap {
            router: Arc::clone(&state.shared.router),
        }),
        blog: Arc::new(blog),
        local_posts: Arc::new(BundledBlogPosts),
        warnings: Arc::new(WarnLog),
    }
}

fn resource_hubs_state(state: &Arc<ServerState>) -> ResourceHubsState {
    let shared = &state.shared;
    let sections = &state.config.sections;
    let plugins = shared_stores(shared)
        .map(|stores| -> Arc<dyn PluginTable> { Arc::new(PostgresPluginTable { stores }) });
    ResourceHubsState {
        agents: Arc::clone(&shared.agents.registry),
        public_agent_groups: Arc::new(PublicAgentGroups {
            overrides: Arc::clone(&shared.config_sync.runtime_overrides),
            seed: sections.agent_routes.public_agent_groups.clone(),
        }),
        mcp: Arc::clone(&shared.mcp_registry.servers),
        plugins,
        custom_urls: CustomUrls {
            proxy_base_url: sections.proxy_base_url.proxy_base_url.clone(),
        },
    }
}
