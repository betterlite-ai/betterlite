use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_config::rag::document::RAGIngestResponse;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::rag::ingestion::ocr::OcrOperation;
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_rag::rag_ingest_entry::entry::{IngestCall, aingest};
use betterlite_rag::rag_ingest_entry::registry::deps::RagIngestDeps;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::rag_query_call::entry::{QueryCall, aquery};
use betterlite_sdk::rag_query_call::pipeline::native::{
    NativeQuerySteps, VectorStoreCost, VectorStoreRerank, VectorStoreSearch,
};
use betterlite_sdk::rag_query_call::pipeline::{QueryAnswer, QueryRequest};
use tracing::Instrument as _;

use crate::app::inference::router_calls::router_calls;
use crate::rag_ingest_store::store::{RagIngestStore, SaveCall};
use crate::state::ServerState;

#[async_trait]
pub trait Calls: Send + Sync {
    async fn ingest(
        &self,
        call: IngestCall,
        data: JsonObject,
    ) -> Result<RAGIngestResponse, ErrorClass>;
    async fn query(&self, request: QueryRequest) -> Result<QueryAnswer, ErrorClass>;
}

#[async_trait]
pub trait Persistence: Send + Sync {
    async fn record(&self, call: SaveCall<'_>);
}

#[async_trait]
impl Persistence for RagIngestStore {
    async fn record(&self, call: SaveCall<'_>) {
        self.save(call).await;
    }
}

pub struct Native {
    pub server: Arc<ServerState>,
    pub ingestion: RagIngestDeps,
    pub ocr_router: Option<Arc<dyn OcrOperation>>,
    pub search: Arc<dyn VectorStoreSearch>,
    pub rerank: Arc<dyn VectorStoreRerank>,
    pub pricing: Arc<dyn VectorStoreCost>,
    pub completion: Arc<dyn CallTarget>,
}

#[async_trait]
impl Calls for Native {
    async fn ingest(
        &self,
        mut call: IngestCall,
        data: JsonObject,
    ) -> Result<RAGIngestResponse, ErrorClass> {
        // base_ingestion takes router.aocr only while the proxy serves a router, litellm.aocr without one
        if self.server.shared.router_views.current().is_some() {
            call.router = self.ocr_router.as_ref().map(Arc::clone);
        }
        // Only the client logging layer consumes ingest kwargs. Keep them out of provider options.
        let log = self.log("aingest", "", &data)?;
        let span = tracing::debug_span!(
            "aingest",
            call_id = %log.litellm_call_id,
            trace_id = %log.litellm_trace_id
        );
        aingest(call, &self.ingestion)
            .instrument(span)
            .await
            .map_err(|raised| raised.class)
    }

    async fn query(&self, mut request: QueryRequest) -> Result<QueryAnswer, ErrorClass> {
        let context = CallContext::start(CallInputs {
            now: SystemTime::now,
            id: self.server.executor.next_id,
            deadline: None,
            privacy: false,
        });
        let log = self.log("aquery", &request.model, &request.extras)?;
        request.logging = Some(LoggingHandle {
            state: Arc::new(Mutex::new(log)),
            correlation: Arc::new(Mutex::new(CorrelationContext::default())),
            deferred: Arc::new(Mutex::new(None)),
        });
        if self.server.shared.router_views.current().is_some() {
            let router =
                router_calls(&self.server).map_err(|error| plain_error(&error.to_string()))?;
            request.router = Some(router.completion);
        }
        let steps = NativeQuerySteps {
            search: self.search.as_ref(),
            rerank: self.rerank.as_ref(),
            pricing: self.pricing.as_ref(),
            completion: self.completion.as_ref(),
        };
        let call = QueryCall {
            steps: &steps,
            context: &context,
            redactor: &self.server.executor.redactor,
        };
        aquery(request, call).await.map_err(|raised| raised.class)
    }
}

impl Native {
    fn log(&self, kind: &str, model: &str, data: &JsonObject) -> Result<LoggingState, ErrorClass> {
        let id = if let Some(Json::Text(value)) = data.get("litellm_call_id") {
            value.clone()
        } else {
            (self.server.executor.next_id)().to_string()
        };
        logging_state(&self.server.executor.redactor, kind, model, &id, data)
            .map_err(|error| plain_error(&error.to_string()))
    }
}
