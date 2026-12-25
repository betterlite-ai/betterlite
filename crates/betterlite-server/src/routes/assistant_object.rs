use std::sync::Arc;

use axum::Router;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::assistant_read_delete::sdk_dispatch::NoSources;

use crate::api::assistant_object_routes::ObjectState;
use crate::api::assistant_object_routes::hooks::PassThroughHooks;
use crate::api::assistant_object_routes::objects::{AssistantObjects, DispatcherObjects};
use crate::api::assistant_object_routes::routes as object_routes;
use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let objects: Arc<dyn AssistantObjects> = Arc::new(DispatcherObjects::<_, NoSources> {
        server: Arc::clone(state),
        transport: Arc::new(state.shared.client.clone()),
        sources: NoSources,
        limits: ApiLimits::default(),
    });
    object_routes(Arc::new(ObjectState {
        objects,
        hooks: Arc::new(PassThroughHooks),
        version: String::from(env!("CARGO_PKG_VERSION")),
        detailed_timing: state.config.sections.detailed_timing,
        limits: ApiLimits::default(),
    }))
}
