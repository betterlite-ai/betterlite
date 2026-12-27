use std::sync::{Arc, PoisonError};

use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_router::router_core::services::RouteServices as _;
use indexmap::IndexMap;

use crate::routing::model_rate_limits::logger::ModelRateLimitLogger;
use crate::routing::router_core::RouterServices;
use crate::state::ServerState;

// add_optional_pre_call_checks appends each check it builds to litellm.callbacks, so request logging reaches the prompt caching pins and the tpm counts
pub(super) fn register_check_loggers(state: &ServerState, services: &Arc<RouterServices>) {
    let mut loggers: Vec<Arc<dyn CallbackLogger>> = Vec::new();
    if services.prompt_affinity().is_some() {
        loggers.push(Arc::<RouterServices>::clone(services));
    }
    if services.model_rate_limits().is_some() {
        loggers.push(Arc::new(ModelRateLimitLogger {
            services: Arc::clone(services),
        }));
    }
    let mut registry = state
        .shared
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    for logger in loggers {
        let identity = CallbackIdentity {
            class_name: logger.callback_name().to_owned(),
            attributes: IndexMap::new(),
        };
        let sink = CallbackSink::Logger(logger);
        let registration = registry.register(identity, sink, CallbackList::Callbacks);
        tracing::debug!(?registration, "router pre-call check registration");
    }
}
