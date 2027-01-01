use std::sync::Arc;

use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::tool_spend::TokioPause;
use betterlite_server::shared_ports::cache::ResponseCacheReinit;

use super::super::loading::Loaded;
use super::super::model_sync::ModelSyncParts;
use super::super::shared::Shared;
use super::failures;
use crate::db_object_sync::object_rows::DatabaseObjectRows;
use crate::db_object_sync::settings_reloads::secret_manager::SelectingSecretManager;
use crate::db_object_sync::settings_reloads::semantic_filter::SemanticFilterSlotReload;
use crate::db_object_sync::settings_reloads::websearch::WebsearchCallbacks;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::LifespanInputs;
use crate::lifespan::config_load::non_llm::LoadedNonLlm;
use crate::lifespan::sync_wiring::object_store::{
    DatabaseObjectStore, ReloadInputs, StoreInputs, object_store,
};
use crate::lifespan::sync_wiring::overlay::OverlayBuild;

pub(super) struct Loaders<'run> {
    pub(super) inputs: &'run LifespanInputs,
    pub(super) shared: &'run Shared,
    pub(super) loaded: &'run Loaded,
    pub(super) model: &'run ModelSyncParts,
    pub(super) non_llm: &'run LoadedNonLlm,
}

impl Loaders<'_> {
    pub(super) fn store(
        &self,
        database: &DatabaseHandle,
        overlay: &OverlayBuild,
    ) -> DatabaseObjectStore {
        let guards = &self.loaded.guardrails;
        let rows = DatabaseObjectRows::new(
            database.clone(),
            Arc::clone(&guards.runtime),
            Arc::clone(&guards.policies.policies),
            Arc::clone(&guards.policies.attachments),
            Arc::clone(&guards.tool_policies),
        );
        object_store(StoreInputs {
            mcp: Arc::clone(&self.non_llm.mcp),
            values: &self.loaded.values,
            database,
            overlay: &overlay.state,
            environment: &self.shared.environment,
            pass_through: &self.non_llm.pass_through,
            config_params: &self.model.config_params,
            rows,
            reloads: self.reloads(),
        })
    }

    fn reloads(&self) -> ReloadInputs {
        let config = &self.inputs.config;
        let logging = &self.shared.proxy_logging;
        let cache = &self.loaded.cache.runtime;
        ReloadInputs {
            periodic_reloads: Arc::clone(&self.shared.reloads),
            reload_sources: self.model.reload.sources.clone(),
            cache_settings: Arc::clone(&cache.settings),
            cache_reinit: Arc::<ResponseCacheReinit>::clone(&cache.reinit),
            selection: SelectingSecretManager {
                manager: Arc::clone(&self.shared.secrets.manager),
                settings: config.sections.key_management_settings.clone(),
                ssl_verify: config.litellm_settings.ssl_verify.clone(),
            },
            clock: Arc::new(SystemWriteClock),
            pause: Arc::new(TokioPause),
            failures: failures(logging),
            websearch: Arc::new(WebsearchCallbacks::new(logging)),
            semantic_filter: Arc::new(SemanticFilterSlotReload::new(logging)),
            semantic_filter_router: self.inputs.semantic_filter_router.clone(),
        }
    }
}
