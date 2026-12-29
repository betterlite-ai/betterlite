use super::{Endpoints, NativeRouter, NativeRouterEndpoints, Services};
use crate::responses::session::SessionState;
use crate::router_call::native::video_usage::install_text;
use async_trait::async_trait;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_records::BatchRecords;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_router_ports::call_ports::batch_calls::{
    BatchCredentialsAdapter, LlmProviderAdapter,
};
use betterlite_router_ports::call_ports::batch_retrieve::{HealthyListAdapter, ModelListAdapter};
use betterlite_router_ports::call_ports::call_types::{Owners, call_types, vector::VectorAdapter};
use betterlite_router_ports::call_ports::fallbacks::BlockingFallbacksAdapter;
use betterlite_router_ports::call_ports::pre_call::{PreCallChecksAdapter, PreCallConfig};
use betterlite_router_ports::router_caches::RouterCaches;
use betterlite_router_ports::router_caches::attempts::AttemptLeg;
use betterlite_router_ports::router_caches::generic_attempts::ExecutorCallbacks;
use betterlite_sdk::router_batch_calls::{BatchCallPorts, RouterBatchCalls};
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::executors::DuplicateCallType;
use betterlite_sdk::router_call_types::ports::{Answer, Assistants, Executor};
use betterlite_sdk::router_call_types::{CallRoute, RouterCallType, route_for};
use betterlite_sdk::router_single_calls::RouterSingleCalls;
use betterlite_transcribe::vector_store_contracts::executor::DirectEmbeddingExecutor;
use rand::SeedableRng as _;
use std::sync::{Arc, Mutex, PoisonError};
pub(super) struct AssistantCalls;
#[async_trait]
impl Assistants for AssistantCalls {
    async fn assistants(&self, request: GenericRequest) -> Answer {
        Err(GenericError::UnknownCallType(request.call_type))
    }
}
#[cfg_attr(test, mutants::skip)]
impl Services {
    fn batch_ports(&self) -> BatchCallPorts {
        let source = || Arc::clone(&self.source);
        BatchCallPorts {
            models: Arc::new(ModelListAdapter { source: source() }),
            healthy: Arc::new(HealthyListAdapter {
                source: source(),
                services: Arc::clone(&self.fallbacks.services),
            }),
            credentials: Arc::new(BatchCredentialsAdapter {
                source: source(),
                credentials: Arc::new(CredentialSnapshot::default),
            }),
            llm_providers: Arc::new(LlmProviderAdapter { source: source() }),
            records: BatchRecords {
                limits: ApiLimits::default(),
            },
        }
    }
    fn single(
        &self,
        entries: Vec<(String, Executor)>,
    ) -> Result<RouterSingleCalls, DuplicateCallType> {
        RouterSingleCalls::new(
            self.parts.completion.clone(),
            Arc::new(BlockingFallbacksAdapter {
                source: Arc::clone(&self.source),
                config: Arc::clone(&self.fallbacks),
            }),
            Arc::new(PreCallChecksAdapter {
                source: Arc::clone(&self.source),
                config: Arc::new(PreCallConfig::default()),
            }),
            entries,
        )
    }
    fn observed(
        &self,
        caches: &RouterCaches,
        leg: fn(&str) -> AttemptLeg,
    ) -> Vec<(String, Executor)> {
        let source = &self.source;
        let clock = &self.parts.completion.parts.clock;
        ExecutorCallbacks::wrap(&self.entries, |name, inner| {
            ExecutorCallbacks::new(inner, source, caches, clock, leg(name))
        })
    }
    pub(super) fn build(
        &self,
        router: &NativeRouter,
    ) -> Result<NativeRouterEndpoints, DuplicateCallType> {
        let caches = &router.caches;
        let mut entries = self.observed(caches, |_| AttemptLeg::Async);
        if let Ok(current) = self.source.current() {
            let clock = &self.parts.completion.parts.clock;
            install_text(&mut entries, &current, caches, clock);
        }
        let single = Arc::new(self.single(entries.clone())?);
        let blocking = self.single(self.observed(caches, |_| AttemptLeg::Sync))?;
        let batch = Arc::new(RouterBatchCalls::new(
            self.parts.clone(),
            self.batch_ports(),
            entries,
        )?);
        let session = Arc::clone(&router.session);
        let owners = Owners {
            fallbacks: Arc::clone(&self.fallbacks),
            assistants: Arc::new(AssistantCalls),
            embeddings: Arc::new(VectorAdapter {
                source: Arc::clone(&self.source),
                single: Arc::clone(&single),
                direct: Arc::new(move || Ok(direct(&session))),
            }),
        };
        let factory = call_types(
            Arc::clone(&self.source),
            Arc::clone(&router.generic),
            &self.parts,
            self.observed(caches, factory_leg),
            owners,
        )?;
        Ok(NativeRouterEndpoints(Endpoints {
            redactor: router.session.redactor.clone(),
            completion: self.parts.completion.clone(),
            single,
            blocking,
            batch,
            factory,
        }))
    }
}
// RouterCallTypes::by_model takes generic_call_blocking for these two routes.
pub(super) fn factory_leg(name: &str) -> AttemptLeg {
    if let Ok(kind) = RouterCallType::from_name(name)
        && matches!(
            route_for(kind),
            CallRoute::SyncGeneric | CallRoute::SyncVectorStore
        )
    {
        AttemptLeg::Sync
    } else {
        AttemptLeg::Async
    }
}
pub(super) fn direct(session: &SessionState) -> DirectEmbeddingExecutor {
    let base = &session.executor;
    let executor = ChatExecutor {
        vertex_dispatch_settings: base.vertex_dispatch_settings.clone(),
        vertex_chat: base.vertex_chat.clone(),
        client: base.client.clone(),
        deployments: Vec::new(),
        catalog: base.catalog.clone(),
        random: Mutex::new(
            base.random
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .fork(),
        ),
        clock: base.clock,
        next_id: base.next_id,
        mock: base.mock.clone(),
        mock_chat: base.mock_chat,
        mock_embedding: base.mock_embedding,
        redactor: base.redactor.clone(),
        model_cost: Arc::clone(&base.model_cost),
    };
    DirectEmbeddingExecutor {
        executor,
        deployments: Vec::new(),
        defaults: session.defaults.clone(),
        catalog: Arc::clone(&session.catalog),
    }
}
