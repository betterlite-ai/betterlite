use std::sync::Arc;

use betterlite_core::api::api_boundaries::ApiLimits;

use crate::api::file_content_route::catalog::{ConfigCatalog, ContentGrants};
use crate::api::file_content_route::key::ContentKey;
use crate::api::file_content_route::open::ProductionOpener;
use crate::api::file_content_route::ports::{CatalogSlot, SilentHooks};
use crate::api::file_content_route::state::FileContentState;
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::proxy_router::handle::RouterHandle;
use crate::state::ServerState;

// The proxy's llm_router as the content catalog: the installed router on each request, and no catalog while the handle is empty.
pub(crate) struct InstalledCatalog {
    pub(crate) routers: Arc<RouterHandle>,
}

impl CatalogSlot<ConfigCatalog> for InstalledCatalog {
    fn current(&self) -> Option<Arc<ConfigCatalog>> {
        self.routers
            .get()
            .map(|router| Arc::new(ConfigCatalog { router }))
    }
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn state(
    state: &Arc<ServerState>,
) -> Arc<FileContentState<ConfigCatalog, ContentGrants<'static, ConfigCatalog>>> {
    let content = FileContentState {
        catalog: Arc::new(InstalledCatalog {
            routers: Arc::clone(&state.shared.router),
        }),
        grants: Arc::new(ContentGrants::Configured {
            max_recurse_depth: state.auth_model_patterns.max_recurse_depth,
        }),
        opener: Arc::new(ProductionOpener::new(state)),
        hooks: Arc::new(SilentHooks),
        pre_call: Arc::new(PreCallStep::<ContentKey>::standalone(
            PreCallSettings::default(),
        )),
        managed_files: None,
        require_managed_files: state
            .config
            .sections
            .file_upload_options
            .require_managed_files,
        request_body: state.config.sections.request_body,
        limits: ApiLimits::default(),
        detailed_timing: state.config.sections.detailed_timing,
        version: String::from(env!("CARGO_PKG_VERSION")),
    };
    Arc::new(content)
}
