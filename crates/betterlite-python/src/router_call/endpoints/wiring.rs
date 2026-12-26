use crate::responses::session::SessionState;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_transcribe::vector_store_contracts::executor::DirectEmbeddingExecutor;
use rand::SeedableRng as _;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use async_trait::async_trait;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_records::BatchRecords;
use betterlite_router_ports::call_ports::batch_calls::{
    BatchCredentialsAdapter, LlmProviderAdapter,
};
use betterlite_router_ports::call_ports::batch_retrieve::{HealthyListAdapter, ModelListAdapter};
use betterlite_router_ports::call_ports::call_types::{Owners, call_types, vector::VectorAdapter};
use betterlite_router_ports::call_ports::fallbacks::BlockingFallbacksAdapter;
use betterlite_router_ports::call_ports::pre_call::{PreCallChecksAdapter, PreCallConfig};
use betterlite_sdk::router_batch_calls::{BatchCallPorts, RouterBatchCalls};
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::executors::DuplicateCallType;
use betterlite_sdk::router_call_types::ports::{Answer, Assistants};
use betterlite_sdk::router_single_calls::RouterSingleCalls;

use super::{Endpoints, NativeRouter, NativeRouterEndpoints, Services};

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

    fn single(&self) -> Result<RouterSingleCalls, DuplicateCallType> {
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
            self.entries.clone(),
        )
    }

    pub(super) fn build(
        &self,
        router: &NativeRouter,
    ) -> Result<NativeRouterEndpoints, DuplicateCallType> {
        let single = Arc::new(self.single()?);
        let batch = Arc::new(RouterBatchCalls::new(
            self.parts.clone(),
            self.batch_ports(),
            self.entries.clone(),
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
            self.entries.clone(),
            owners,
        )?;
        Ok(NativeRouterEndpoints(Endpoints {
            completion: self.parts.completion.clone(),
            single,
            batch,
            factory,
        }))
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
