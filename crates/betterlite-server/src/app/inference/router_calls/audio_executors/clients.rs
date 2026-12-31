use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::DeploymentClients;
use betterlite_sdk::router_completion::types::{Deployment, DeploymentSlot, RouterError};
use betterlite_sdk::router_completion::{RouterCompletion, RouterCompletionParts};

use super::MEDIA_KEY;

pub(super) const OVERRIDES: &str = "_betterlite_speech_overrides";

struct Clients(Arc<dyn DeploymentClients>);

impl DeploymentClients for Clients {
    fn update(&self, deployment: &Deployment, request: &mut RequestMap) -> Result<(), RouterError> {
        self.0.update(deployment, request)?;
        // This is the last point where the fallback's overrides are separate from the selected deployment's credentials.
        if request.contains_key(MEDIA_KEY) {
            let fields = ["custom_llm_provider", "api_key", "extra_headers"]
                .into_iter()
                .filter_map(|key| Some((key.to_owned(), request.shift_remove(key)?)))
                .collect();
            request.insert(OVERRIDES.to_owned(), Json::Object(fields));
        }
        Ok(())
    }

    fn sync_client(&self, deployment: &Deployment, request: &RequestMap) -> Json {
        self.0.sync_client(deployment, request)
    }

    fn async_client(&self, deployment: &Deployment, request: &RequestMap) -> Json {
        self.0.async_client(deployment, request)
    }

    fn slot(
        &self,
        deployment: &Deployment,
        request: &RequestMap,
    ) -> Result<Option<Box<dyn DeploymentSlot>>, RouterError> {
        self.0.slot(deployment, request)
    }
}

pub(in crate::app::inference::router_calls) fn for_single_calls(
    router: &RouterCompletion,
) -> RouterCompletion {
    let source = &router.parts;
    let parts = RouterCompletionParts {
        api_base: Arc::clone(&source.api_base),
        routing: Arc::clone(&source.routing),
        stamps: Arc::clone(&source.stamps),
        fallbacks: Arc::clone(&source.fallbacks),
        helpers: Arc::clone(&source.helpers),
        streams: Arc::clone(&source.streams),
        reasoning: Arc::clone(&source.reasoning),
        compaction: Arc::clone(&source.compaction),
        scheduler: Arc::clone(&source.scheduler),
        metrics: Arc::clone(&source.metrics),
        clients: Arc::new(Clients(Arc::clone(&source.clients))),
        prompts: Arc::clone(&source.prompts),
        silent: source.silent.clone(),
        clock: Arc::clone(&source.clock),
        metadata: Arc::clone(&source.metadata),
        bridge: Arc::clone(&source.bridge),
        async_target: Arc::clone(&source.async_target),
        sync_target: Arc::clone(&source.sync_target),
    };
    RouterCompletion {
        parts: Arc::new(parts),
        settings: Arc::clone(&router.settings),
        counters: Arc::clone(&router.counters),
    }
}
