use std::sync::Arc;

use axum::Router;
use betterlite_core::api::api_boundaries::ApiLimits;
use tokio_util::task::TaskTracker;

use crate::api::file_content_route::catalog::{ConfigCatalog, ConfigGrants};
use crate::api::file_content_route::key::ContentKey;
use crate::api::file_content_route::open::ProductionOpener;
use crate::api::file_content_route::ports::SilentHooks;
use crate::api::file_content_route::state::FileContentState;
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::state::ServerState;

// the three content aliases, mounted ahead of the generic file-id routes
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let content = FileContentState {
        catalog: Some(Arc::new(ConfigCatalog::from_config(&state.config))),
        grants: Arc::new(ConfigGrants {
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
        tasks: TaskTracker::new(),
    };
    Arc::new(content).router()
}
