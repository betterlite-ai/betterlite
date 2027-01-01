use std::fmt;
use std::sync::{Arc, Mutex, Once, PoisonError};

use betterlite_http::proxy::handoff::Handoff;
use betterlite_logging::logging_failure::FailureClock;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::provider::Provider;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_vertex::cache_lookup::target::CACHE_ENDPOINT;
use chrono::{DateTime, FixedOffset};
use http::Method;

use crate::app::inference::router_completion::identity::isolated_calls::isolated;
use crate::proxy_logging::failure_ports::runtime::FailureRuntime;
use crate::routes::chat::streaming::ChatCalls;
use crate::server::chat_setup::provider_call::vertex_entry;

impl FailureClock for FailureRuntime {
    fn now(&self) -> DateTime<FixedOffset> {
        self.clock.now()
    }
}

struct ApiStart {
    clock: Arc<dyn FailureClock>,
    state: Arc<Mutex<LoggingState>>,
    first: Option<Once>,
    vertex: bool,
}

impl fmt::Debug for ApiStart {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ApiStart")
            .field("first", &self.first)
            .field("vertex", &self.vertex)
            .finish_non_exhaustive()
    }
}

impl Handoff for ApiStart {
    fn before_send(&self, method: &Method, path: &str) {
        // Vertex also uses this client to create caches and fetch media metadata before generation.
        let cache = self.vertex && path.rsplit(['/', ':']).next() == Some(CACHE_ENDPOINT);
        if method != Method::POST || cache {
            return;
        }
        let stamp = || {
            let started = Json::Text(self.clock.now().to_rfc3339());
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state
                .model_call_details
                .insert("api_call_start_time".to_owned(), started);
        };
        if let Some(first) = &self.first {
            first.call_once(stamp);
        } else {
            stamp();
        }
    }
}

pub(in crate::app::inference::router_completion) fn attach<'call>(
    calls: Arc<ChatCalls>,
    deployment: &ChatDeployment,
    log: Option<(&'call LoggingHandle, Arc<dyn FailureClock>)>,
) -> (Arc<ChatCalls>, Option<&'call LoggingHandle>) {
    let Some((handle, clock)) = log else {
        return (calls, None);
    };
    let root = &calls.executor.client;
    let bedrock = calls.attempt.bedrock.as_ref();
    let id = bedrock.map_or(&deployment.model_id, |(key, _)| key);
    let mut client = root.deployments.get(id).unwrap_or(root).clone();
    // The deployment has already been selected. Only this request's client carries the logging handle.
    client.deployments = Arc::default();
    let provider = Provider::slug(deployment);
    client.handoff = Some(Arc::new(ApiStart {
        clock,
        state: Arc::clone(&handle.state),
        // Only OpenAI calls pre_call again when it resends a repaired request.
        first: (provider != "openai").then(Once::new),
        vertex: vertex_entry(deployment).is_some(),
    }));
    let timed = isolated(
        &calls,
        client,
        calls.executor.mock.clone(),
        None,
        calls.attempt.bedrock.clone(),
    );
    (Arc::new(timed), Some(handle))
}
