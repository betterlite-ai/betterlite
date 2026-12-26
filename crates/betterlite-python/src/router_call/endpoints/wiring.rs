use std::sync::Arc;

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

use super::{NativeRouter, NativeRouterEndpoints, Services, provider};

pub(super) struct AssistantCalls;

#[async_trait]
impl Assistants for AssistantCalls {
    async fn assistants(&self, request: GenericRequest) -> Answer {
        Err(GenericError::UnknownCallType(request.call_type))
    }
}

impl Services {
    #[cfg_attr(test, mutants::skip)]
    fn batch_ports(&self) -> BatchCallPorts {
        let source = &self.source;
        BatchCallPorts {
            models: Arc::new(ModelListAdapter {
                source: Arc::clone(source),
            }),
            healthy: Arc::new(HealthyListAdapter {
                source: Arc::clone(source),
                services: Arc::clone(&self.fallbacks.services),
            }),
            credentials: Arc::new(BatchCredentialsAdapter {
                source: Arc::clone(source),
                credentials: Arc::new(CredentialSnapshot::default),
            }),
            llm_providers: Arc::new(LlmProviderAdapter {
                source: Arc::clone(source),
            }),
            records: BatchRecords {
                limits: ApiLimits::default(),
            },
        }
    }

    #[cfg_attr(test, mutants::skip)]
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

    #[cfg_attr(test, mutants::skip)]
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
        let client = router.client.clone();
        let owners = Owners {
            fallbacks: Arc::clone(&self.fallbacks),
            assistants: Arc::new(AssistantCalls),
            embeddings: Arc::new(VectorAdapter {
                source: Arc::clone(&self.source),
                single: Arc::clone(&single),
                direct: Arc::new(move || provider::direct(&client)),
            }),
        };
        let factory = call_types(
            Arc::clone(&self.source),
            Arc::clone(&router.generic),
            &self.parts,
            self.entries.clone(),
            owners,
        )?;
        Ok(NativeRouterEndpoints {
            single,
            batch,
            factory,
        })
    }
}
