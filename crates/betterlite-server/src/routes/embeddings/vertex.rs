use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::operation::embedding::{
    EmbeddingCall, EmbeddingCallInput, EmbeddingFailure, EmbeddingResult,
};
use betterlite_openai::chat::deployment::Provider as DeploymentProvider;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;

use super::EmbeddingCalls;
use super::provider_route::embedding_mocks_resolve;

// a vertex_ai deployment reaches the installed Vertex call unless a configured mock answers first, as on every other provider
struct VertexFirst {
    installed: Arc<dyn EmbeddingCall>,
    plain: EmbeddingCalls,
}

pub(super) fn calls(
    executor: Arc<ChatExecutor>,
    vertex: Option<Arc<dyn EmbeddingCall>>,
    azure: &Arc<Composition>,
    regional: Option<Arc<RegionalRuntime>>,
) -> Arc<dyn EmbeddingCall> {
    let plain = EmbeddingCalls {
        executor,
        azure: Arc::clone(azure),
        regional,
    };
    match vertex {
        Some(installed) => Arc::new(VertexFirst { installed, plain }),
        None => Arc::new(plain),
    }
}

#[async_trait]
impl EmbeddingCall for VertexFirst {
    async fn embed(
        &self,
        call: EmbeddingCallInput<'_>,
    ) -> Result<EmbeddingResult, EmbeddingFailure> {
        let executor = &self.plain.executor;
        if matches!(&call.deployment.provider, DeploymentProvider::Unsupported { model } if model.starts_with("vertex_ai/"))
            && !embedding_mocks_resolve(executor, &call.deployment, call.request)
                .map_err(EmbeddingFailure::Route)?
        {
            return self.installed.embed(call).await;
        }
        self.plain.embed(call).await
    }
}
