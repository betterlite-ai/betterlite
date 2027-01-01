mod adapters;
mod key;
mod preparer;
mod router_view;
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::types::Config;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::datadog::apm::NullTracer;
use betterlite_models::resolution::CatalogTables;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::deployment_catalog::types::Authority;
use tokio_util::task::TaskTracker;

use self::adapters::{HierarchicalSettings, ManagedStores, StreamOptions};
use self::key::StepKey;
use self::preparer::Preparation;
use self::router_view::ProxyRouterView;
use crate::api::vector_search_routes::registry::Stores;
use crate::app::inference::pre_call_hooks::compression::RequestGuardrails;
use crate::app::inference::pre_call_hooks::pre_call_hook_ports;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::ports::{
    PreCallPorts, RequestPreparer, RouterSettingsSource, VectorStoreAccess,
};
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::proxy_router::router::ProxyRouter;
use crate::proxy_router::standby::ServingRouter;
use crate::state::ServerState;
use crate::state::shared::{SharedCli, routed_stores};

// the request-independent ports and settings; the hook ports share one request's arming state, so each call binds its own
struct ProductionStep {
    state: Arc<ServerState>,
    router: ServingRouter,
    tables: Arc<CatalogTables>,
    preparer: Arc<dyn RequestPreparer<StepKey>>,
    vector_stores: Arc<dyn VectorStoreAccess<StepKey>>,
    settings: PreCallSettings,
    loggers: Arc<dyn LoggerResolver>,
    // the key and team router settings are read only while a router is installed, as with LiteLLM's llm_router
    installed_router_only: bool,
}

// reads no router settings, for a request that reaches the step while no router is installed
struct NoRouterSettings;

#[async_trait]
impl RouterSettingsSource<StepKey> for NoRouterSettings {
    async fn router_settings(&self, _key: &StepKey) -> Result<Option<JsonMap>, PreCallFailure> {
        Ok(None)
    }
}

// B8801's step over the production ports; callers build it once with their routes and keep the Arc
#[must_use]
pub fn pre_call_step(state: &Arc<ServerState>) -> Arc<dyn PreCall<UserAPIKeyAuth>> {
    step_over(
        state,
        step_settings(
            &state.config,
            ModelDefaults::from(&state.config.sections.moderation_model),
            state.shared.cli.clone(),
        ),
        false,
    )
}

// the step of a route whose LiteLLM handler reads the key's and team's router settings only when llm_router is set
#[must_use]
pub fn installed_router_step(state: &Arc<ServerState>) -> Arc<dyn PreCall<UserAPIKeyAuth>> {
    step_over(
        state,
        step_settings(
            &state.config,
            ModelDefaults::from(&state.config.sections.moderation_model),
            state.shared.cli.clone(),
        ),
        true,
    )
}

// the same production ports under a route's own settings: image generation's empty defaults, vector search's CLI flags
#[must_use]
pub fn step_over(
    state: &Arc<ServerState>,
    settings: PreCallSettings,
    installed_router_only: bool,
) -> Arc<dyn PreCall<UserAPIKeyAuth>> {
    Arc::new(ProductionStep {
        tables: Arc::new(CatalogTables::new(Arc::clone(&state.shared.model_cost))),
        preparer: Arc::new(Preparation {
            state: Arc::clone(state),
        }),
        vector_stores: Arc::new(ManagedStores {
            stores: Stores::new(state, routed_stores(state)),
        }),
        router: ServingRouter::configured(state, |error| {
            tracing::warn!(%error, "the config router did not build");
        }),
        settings,
        loggers: state.callback_loggers.resolver(),
        state: Arc::clone(state),
        installed_router_only,
    })
}

// base_process_llm_request reads the CLI model and the user_* overrides initialize stored; image generation passes none
#[must_use]
pub fn step_settings(
    config: &Config,
    model_defaults: ModelDefaults,
    cli: SharedCli,
) -> PreCallSettings {
    PreCallSettings {
        fallback_errors: config.sections.fallback_errors.clone(),
        pre_call: config.sections.pre_call.clone(),
        overrides: cli.cli_overrides,
        user_model: cli.user_model,
        model_defaults,
    }
}

#[async_trait]
impl PreCall<UserAPIKeyAuth> for ProductionStep {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        let key = StepKey::from(input.key);
        let tasks = input
            .request
            .extensions
            .get::<TaskTracker>()
            .cloned()
            .unwrap_or_default();
        let router = self.router.current().await;
        let step = PreCallStep {
            ports: self.ports(&key, &tasks, router),
            settings: self.settings.clone(),
            loggers: Arc::clone(&self.loggers),
            redactor: Arc::clone(&self.state.redactor),
        };
        step.pre_call(PreCallInput {
            data: input.data,
            request: input.request,
            key: &key,
            route_type: input.route_type,
            version: input.version,
            model: input.model,
            skip_guardrails: input.skip_guardrails,
        })
        .await
    }
}

impl ProductionStep {
    // the runtime guardrail handler is not on the server state, so no compression guardrail is active for arming
    fn ports(
        &self,
        key: &StepKey,
        tasks: &TaskTracker,
        router: Option<Arc<ProxyRouter>>,
    ) -> PreCallPorts<StepKey> {
        let request = RequestGuardrails {
            active: Vec::new(),
            authority: Authority {
                team_id: team_id(&key.auth),
                proxy_admin: auth_is_proxy_admin(&key.auth),
            },
        };
        let hooks = pre_call_hook_ports::<StepKey>(&self.state, tasks, request);
        let router_settings: Arc<dyn RouterSettingsSource<StepKey>> =
            if self.installed_router_only && self.state.shared.router_views.current().is_none() {
                Arc::new(NoRouterSettings)
            } else {
                Arc::new(HierarchicalSettings {
                    state: Arc::clone(&self.state),
                    tasks: tasks.clone(),
                })
            };
        PreCallPorts {
            preparer: Arc::clone(&self.preparer),
            vector_stores: Arc::clone(&self.vector_stores),
            router_settings,
            router: Some(Arc::new(ProxyRouterView {
                state: Arc::clone(&self.state),
                router: router.clone(),
                tables: Arc::clone(&self.tables),
                tasks: tasks.clone(),
            })),
            stream_options: Arc::new(StreamOptions { router }),
            guardrail_merge: hooks.guardrail_merge,
            compression: hooks.compression,
            hooks: hooks.hooks,
            tag_budgets: hooks.tag_budgets,
            retrieval: hooks.retrieval,
            tracer: Arc::new(NullTracer),
        }
    }
}
