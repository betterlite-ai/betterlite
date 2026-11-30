use super::convert::{QueryAnswerWire, QueryWire, SessionWire};
use super::cost::RagPricing;
use super::error::{BuildFailure, class_error};
use crate::completion::RagCompletion;
use crate::rerank::RagRerank;
use crate::vector_search::{RagSearcher, SessionCore, SystemClock, SystemIds};
use async_trait::async_trait;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_sdk::call_setup::correlation::ChatStream;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::rag_query_call::chunks::ModelAnswer;
use betterlite_sdk::rag_query_call::entry::{QueryCall, aquery};
use betterlite_sdk::rag_query_call::pipeline::native::{NativeQuerySteps, VectorStoreRerank};
use betterlite_sdk::rag_query_call::pipeline::{QueryAnswer, QueryRequest, RerankStepCall};
use pyo3::PyErr;
use std::sync::Arc;
use std::time::SystemTime;
use uuid::Uuid;
const EMPTY: &str = "{}";
const RESPONSE_COST: &str = "response_cost";
// litellm.aquery over the wheel's own completion, vector store search and rerank sessions.
pub(crate) struct QuerySession {
    completion: RagCompletion,
    searcher: RagSearcher,
    rerank: RagRerank,
    pricing: RagPricing,
    redactor: Redactor,
}
impl QuerySession {
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn build(session: &SessionWire) -> Result<Self, BuildFailure> {
        let completion_session = text_or_empty(session.completion_session.as_ref())?;
        let completion_settings = text_or_empty(session.completion_settings.as_ref())?;
        let vector_store = text_or_empty(session.vector_store.as_ref())?;
        let rerank_settings = text_or_empty(session.rerank.as_ref())?;
        let cost = text_or_empty(session.cost.as_ref())?;
        Ok(Self {
            completion: RagCompletion::build(&completion_settings, &completion_session)?,
            searcher: RagSearcher {
                core: SessionCore::build(
                    &vector_store,
                    Arc::new(SystemClock::new()),
                    Arc::new(SystemIds),
                )?,
            },
            rerank: RagRerank::build(&rerank_settings, EMPTY)?,
            pricing: RagPricing::build(&cost)?,
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
        })
    }
    // The pipeline's five steps, its settled answer and the class each failure raises.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) async fn run(&self, wire: QueryWire) -> Result<String, PyErr> {
        let context = CallContext::start(CallInputs {
            now: SystemTime::now,
            id: Uuid::new_v4,
            deadline: None,
            privacy: false,
        });
        let request = query_request(wire);
        let rerank = PricedRerank {
            rerank: &self.rerank,
            pricing: &self.pricing,
        };
        let steps = NativeQuerySteps {
            search: &self.searcher,
            rerank: &rerank,
            pricing: &self.pricing,
            completion: &self.completion,
        };
        let call = QueryCall {
            steps: &steps,
            context: &context,
            redactor: &self.redactor,
        };
        let settled = match aquery(request, call).await {
            Ok(QueryAnswer::Response(answer)) => Ok(QueryAnswerWire::Response {
                body: body_of(&answer)?,
            }),
            Ok(QueryAnswer::ChatStream(stream)) => stream_wire(&stream),
            Ok(QueryAnswer::RouterStream(_) | QueryAnswer::ResponsesStream(_)) => Err(unexpected()),
            Err(failure) => Err(class_error(&failure.class)),
        }?;
        serde_json::to_string(&settled).map_err(|source| PyErr::from(BuildFailure::Json(source)))
    }
}
// arerank, with LiteLLM's rerank_cost written into _hidden_params as arerank leaves it
struct PricedRerank<'session> {
    rerank: &'session RagRerank,
    pricing: &'session RagPricing,
}
#[async_trait]
impl VectorStoreRerank for PricedRerank<'_> {
    #[cfg_attr(test, mutants::skip)]
    async fn rerank(&self, call: &RerankStepCall<'_>) -> Result<RerankResponse, ErrorClass> {
        let (mut response, provider) = self.rerank.rerank(call).await?;
        let units = response
            .meta
            .as_ref()
            .and_then(|meta| meta.billed_units.as_ref())
            .and_then(Option::as_ref);
        if let Some(cost) = self.pricing.rerank_cost(call.model, &provider, units) {
            response
                .hidden_params
                .insert(String::from(RESPONSE_COST), cost);
        }
        Ok(response)
    }
}
#[cfg_attr(test, mutants::skip)]
fn query_request(wire: QueryWire) -> QueryRequest {
    QueryRequest {
        model: wire.model,
        messages: wire.messages,
        retrieval_config: wire.retrieval_config,
        rerank: wire.rerank,
        stream: wire.stream,
        vector_store_params: wire.vector_store_params,
        extras: wire.extras,
        router: None,
        logging: None,
    }
}
#[cfg_attr(test, mutants::skip)]
fn text_or_empty(fields: Option<&JsonObject>) -> Result<String, BuildFailure> {
    fields.map_or_else(
        || Ok(String::from(EMPTY)),
        |given| serde_json::to_string(given).map_err(BuildFailure::Json),
    )
}
#[cfg_attr(test, mutants::skip)]
fn stream_wire(stream: &ChatStream) -> Result<QueryAnswerWire, PyErr> {
    let Json::List(items) = &stream.model_response else {
        return Err(class_error(&plain_error(
            "the streaming answer is not a list of chunks",
        )));
    };
    let mut chunks = Vec::with_capacity(items.len());
    for item in items {
        let text = serde_json::to_string(item)
            .map_err(|source| PyErr::from(BuildFailure::Json(source)))?;
        chunks.push(text);
    }
    Ok(QueryAnswerWire::Stream { chunks })
}
#[cfg_attr(test, mutants::skip)]
fn body_of(answer: &ModelAnswer) -> Result<Json, PyErr> {
    let wire =
        serde_json::to_value(answer).map_err(|source| PyErr::from(BuildFailure::Json(source)))?;
    serde_json::from_value(wire).map_err(|source| PyErr::from(BuildFailure::Json(source)))
}
#[cfg_attr(test, mutants::skip)]
fn unexpected() -> PyErr {
    class_error(&plain_error(
        "the query answered a shape this call cannot carry",
    ))
}
