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
use betterlite_router::deployment_catalog::types::Authority;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use tokio_util::task::TaskTracker;

use self::adapters::{HierarchicalSettings, ManagedStores, StreamOptions};
use self::key::StepKey;
use self::preparer::Preparation;
use self::router_view::ProxyRouterView;
use crate::api::file_content_route::catalog::ConfigCatalog;
use crate::api::vector_search_routes::registry::Stores;
use crate::app::inference::pre_call_hooks::compression::RequestGuardrails;
use crate::app::inference::pre_call_hooks::pre_call_hook_ports;
use crate::app::spend::cli_writer_store;
use crate::pre_call::failure::PreCallError;
use crate::pre_call::ports::{
    PreCallPorts, RequestPreparer, StreamOptionsCheck, VectorStoreAccess,
};
use crate::pre_call::rewrites::CliOverrides;
use crate::pre_call_step::{PreCall, PreCallInput, PreCallOutput, PreCallSettings, PreCallStep};
use crate::proxy_router::router::ProxyRouter;
use crate::state::ServerState;

// the request-independent ports and settings; the hook ports share one request's arming state, so each call binds its own
struct ProductionStep {
    state: Arc<ServerState>,
    standby: Option<Arc<ProxyRouter>>,
    tables: Arc<CatalogTables>,
    catalog: Arc<ConfigCatalog>,
    preparer: Arc<dyn RequestPreparer<StepKey>>,
    vector_stores: Arc<dyn VectorStoreAccess<StepKey>>,
    stream_options: Arc<dyn StreamOptionsCheck>,
    settings: PreCallSettings,
    loggers: Arc<dyn LoggerResolver>,
}

// B8801's step over the production ports; callers build it once with their routes and keep the Arc
#[must_use]
pub fn pre_call_step(state: &Arc<ServerState>) -> Arc<dyn PreCall<UserAPIKeyAuth>> {
    let standby = ProxyRouter::build(RouterParts::from_config(&state.config, false))
        .inspect_err(|error| tracing::warn!(%error, "the config router did not build"))
        .ok()
        .map(Arc::new);
    Arc::new(ProductionStep {
        tables: Arc::new(CatalogTables::new(Arc::clone(
            &state.shared.bundled_catalog,
        ))),
        catalog: Arc::new(ConfigCatalog::from_config(&state.config)),
        preparer: Arc::new(Preparation {
            state: Arc::clone(state),
        }),
        vector_stores: Arc::new(ManagedStores {
            stores: Stores::new(state, cli_writer_store(state)),
        }),
        stream_options: Arc::new(StreamOptions {
            handle: Arc::clone(&state.shared.router),
            standby: standby.clone(),
        }),
        standby,
        settings: step_settings(&state.config),
        loggers: state.callback_loggers.resolver(),
        state: Arc::clone(state),
    })
}

// the binary has no CLI model or parameter flags, so every override stays unset
fn step_settings(config: &Config) -> PreCallSettings {
    let moderation = &config.sections.moderation_model;
    PreCallSettings {
        fallback_errors: config.sections.fallback_errors.clone(),
        pre_call: config.sections.pre_call.clone(),
        overrides: CliOverrides {
            temperature: None,
            request_timeout: None,
            max_tokens: None,
            api_base: None,
        },
        user_model: None,
        model_defaults: ModelDefaults {
            completion_model: moderation.completion_model.clone(),
            image_generation_model: moderation.image_generation_model.clone(),
            moderation_model: moderation.moderation_model.clone(),
        },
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
        let step = PreCallStep::new(
            self.ports(&key, &tasks),
            self.settings.clone(),
            Arc::clone(&self.loggers),
        );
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
    fn ports(&self, key: &StepKey, tasks: &TaskTracker) -> PreCallPorts<StepKey> {
        let request = RequestGuardrails {
            active: Vec::new(),
            authority: Authority {
                team_id: team_id(&key.auth),
                proxy_admin: auth_is_proxy_admin(&key.auth),
            },
        };
        let hooks = pre_call_hook_ports::<StepKey>(&self.state, tasks, request);
        PreCallPorts {
            preparer: Arc::clone(&self.preparer),
            vector_stores: Arc::clone(&self.vector_stores),
            router_settings: Arc::new(HierarchicalSettings {
                state: Arc::clone(&self.state),
                tasks: tasks.clone(),
            }),
            router: Some(Arc::new(ProxyRouterView {
                state: Arc::clone(&self.state),
                standby: self.standby.clone(),
                tables: Arc::clone(&self.tables),
                catalog: Arc::clone(&self.catalog),
                tasks: tasks.clone(),
            })),
            stream_options: Arc::clone(&self.stream_options),
            guardrail_merge: hooks.guardrail_merge,
            compression: hooks.compression,
            hooks: hooks.hooks,
            tag_budgets: hooks.tag_budgets,
            retrieval: hooks.retrieval,
            tracer: Arc::new(NullTracer),
        }
    }
}
