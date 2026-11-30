#![cfg(test)]

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::vector_search_execution::config::Params;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::token_cost::GenericCostResult;
use betterlite_openai::api::rerank_contracts::records::{RerankDocument, RerankResponse};
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use rust_decimal::Decimal;
use uuid::Uuid;

use crate::call_setup::RequestMap;
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::error::CallError;
use crate::call_wrapper::state::LoggingHandle;
use crate::call_wrapper::target::CallTarget;
use crate::rag_query_call::error::RagQueryError;
use crate::rag_query_call::params::SearchParams;
use crate::rag_query_call::pipeline::native::{
    NativeQuerySteps, RouterAnswers, VectorStoreCost, VectorStoreRerank, VectorStoreSearch,
};
use crate::rag_query_call::pipeline::tests::logging_handle;
use crate::rag_query_call::pipeline::{
    CompletionStepCall, QueryAnswer, QuerySteps, RerankStepCall, SearchStepCall,
};
use crate::router_completion::types::{AsyncAnswer, RouterError, RouterStream};

const SEARCH: &str = r#"{"data":[{"content":[{"type":"text","text":"alpha"}]}]}"#;
const RERANK: &str = r#"{"results":[{"index":0,"relevance_score":0.9}]}"#;
const ANSWER: &str = r#"{"choices":[{"message":{"role":"assistant","content":"hi"}}]}"#;
const ROUTED_ANSWER: &str = r#"{"choices":[{"message":{"role":"assistant","content":"routed"}}]}"#;

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

fn json(source: &str) -> Json {
    serde_json::from_str(source).expect("the fixture is JSON")
}

fn object(source: &str) -> JsonObject {
    serde_json::from_str(source).expect("the fixture is an object")
}

fn search_response(source: &str) -> VectorStoreSearchResponse {
    serde_json::from_str(source).expect("the fixture is a search response")
}

fn rerank_response(source: &str) -> RerankResponse {
    serde_json::from_str(source).expect("the fixture is a rerank response")
}

fn context() -> CallContext<'static> {
    CallContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::new_v4,
        deadline: None,
        privacy: false,
    })
}

struct SearchFake {
    response: VectorStoreSearchResponse,
}

#[async_trait]
impl VectorStoreSearch for SearchFake {
    async fn search(
        &self,
        _call: &SearchStepCall<'_>,
    ) -> Result<VectorStoreSearchResponse, ErrorClass> {
        Ok(self.response.clone())
    }
}

struct RerankFake {
    response: RerankResponse,
}

#[async_trait]
impl VectorStoreRerank for RerankFake {
    async fn rerank(&self, _call: &RerankStepCall<'_>) -> Result<RerankResponse, ErrorClass> {
        Ok(self.response.clone())
    }
}

struct PricingFake {
    cost: Option<GenericCostResult>,
}

impl VectorStoreCost for PricingFake {
    fn search_cost(
        &self,
        _provider: &str,
        _model: Option<&str>,
        _response: &VectorStoreSearchResponse,
    ) -> Option<GenericCostResult> {
        self.cost
    }
}

struct CompletionFake {
    answer: Json,
    requests: Mutex<Vec<RequestMap>>,
    handles: Mutex<Vec<bool>>,
}

#[async_trait]
impl CallTarget for CompletionFake {
    fn name(&self) -> &'static str {
        "acompletion"
    }

    async fn call(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        lock(&self.requests).push(request);
        lock(&self.handles).push(logging.is_some());
        Ok(CallOutcome::Response(self.answer.clone()))
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.call(request, logging).await
    }
}

struct RouterFake {
    answer: Json,
    requests: Mutex<Vec<RequestMap>>,
}

#[async_trait]
impl RouterAnswers for RouterFake {
    async fn answer(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        lock(&self.requests).push(request);
        Ok(AsyncAnswer::Response(Box::new(self.answer.clone())))
    }
}

struct RouterRefusal {
    class: ErrorClass,
}

#[async_trait]
impl RouterAnswers for RouterRefusal {
    async fn answer(&self, _request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        Err(RouterError::from(self.class.clone()))
    }
}

struct RouterStreamFake;

#[async_trait]
impl RouterAnswers for RouterStreamFake {
    async fn answer(&self, _request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        Ok(AsyncAnswer::Stream(Box::new(RouterStreamFake)))
    }
}

#[async_trait]
impl RouterStream for RouterStreamFake {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        Ok(None)
    }

    async fn close(&mut self) {}

    fn hidden_params(&self) -> JsonObject {
        JsonObject::new()
    }
}

struct Stubs {
    search: SearchFake,
    rerank: RerankFake,
    pricing: PricingFake,
    completion: CompletionFake,
}

impl Stubs {
    fn steps(&self) -> Box<dyn QuerySteps<(), ()> + '_> {
        Box::new(NativeQuerySteps {
            search: &self.search,
            rerank: &self.rerank,
            pricing: &self.pricing,
            completion: &self.completion,
        })
    }
}

fn stubs() -> Stubs {
    Stubs {
        search: SearchFake {
            response: search_response(SEARCH),
        },
        rerank: RerankFake {
            response: rerank_response(RERANK),
        },
        pricing: PricingFake { cost: None },
        completion: CompletionFake {
            answer: json(ANSWER),
            requests: Mutex::new(Vec::new()),
            handles: Mutex::new(Vec::new()),
        },
    }
}

#[tokio::test]
async fn search_delegates_to_the_vector_store_seam() {
    let stubs = stubs();
    let steps = stubs.steps();
    let context = context();
    let params = SearchParams {
        fields: Params::new(),
    };
    let call = SearchStepCall {
        vector_store_id: "vs",
        query: "what",
        max_num_results: Some(3),
        custom_llm_provider: Some("openai"),
        params: &params,
    };
    let response = steps
        .search(&context, &call)
        .await
        .expect("the seam answers");
    assert_eq!(response, search_response(SEARCH));
}

#[tokio::test]
async fn rerank_delegates_to_the_vector_store_seam() {
    let stubs = stubs();
    let steps = stubs.steps();
    let context = context();
    let call = RerankStepCall {
        model: "rerank-model",
        query: "what",
        documents: vec![RerankDocument::Text(String::from("alpha"))],
        top_n: Some(2),
    };
    let response = steps
        .rerank(&context, &call)
        .await
        .expect("the seam answers");
    assert_eq!(response, rerank_response(RERANK));
}

#[test]
fn search_cost_returns_the_pricing_seams_cost() {
    let mut stubs = stubs();
    stubs.pricing.cost = Some(GenericCostResult {
        prompt_cost: Decimal::ONE,
        completion_cost: Decimal::new(2, 1),
    });
    let steps = stubs.steps();
    let response = search_response(SEARCH);
    assert_eq!(
        steps.search_cost("openai", None, &response),
        Some(GenericCostResult {
            prompt_cost: Decimal::ONE,
            completion_cost: Decimal::new(2, 1),
        })
    );
}

#[test]
fn search_cost_returns_none_without_a_priced_model() {
    let stubs = stubs();
    let steps = stubs.steps();
    let response = search_response(SEARCH);
    assert_eq!(steps.search_cost("openai", None, &response), None);
}

#[tokio::test]
async fn complete_sends_the_request_to_the_completion_seam() {
    let stubs = stubs();
    let steps = stubs.steps();
    let context = context();
    let messages = vec![json(r#"{"role":"user","content":"what"}"#)];
    let extras = object(r#"{"temperature":0.5}"#);
    let logging = logging_handle();
    let call = CompletionStepCall {
        model: "gpt-4o",
        messages: &messages,
        stream: true,
        extras: &extras,
        router: None,
        logging: Some(&logging),
    };
    let answer = steps
        .complete(&context, &call)
        .await
        .expect("the seam answers");
    let QueryAnswer::Response(parsed) = answer else {
        panic!("a response body is a model answer");
    };
    assert_eq!(parsed.choices.len(), 1);
    let handles = lock(&stubs.completion.handles).clone();
    assert_eq!(handles, [true]);
    let request = lock(&stubs.completion.requests)
        .pop()
        .expect("the seam saw the request");
    assert_eq!(
        request.get("model"),
        Some(&Json::Text(String::from("gpt-4o")))
    );
    assert_eq!(request.get("stream"), Some(&Json::Bool(true)));
    assert_eq!(request.get("temperature"), Some(&json("0.5")));
    let Some(Json::List(sent)) = request.get("messages") else {
        panic!("the request carries the message list");
    };
    assert_eq!(sent, &messages);
}

#[tokio::test]
async fn complete_answers_through_the_router_when_given() {
    let stubs = stubs();
    let steps = stubs.steps();
    let context = context();
    let messages = vec![json(r#"{"role":"user","content":"what"}"#)];
    let extras = object(r#"{"temperature":0.5}"#);
    let router = RouterFake {
        answer: json(ROUTED_ANSWER),
        requests: Mutex::new(Vec::new()),
    };
    let call = CompletionStepCall {
        model: "gpt-4o",
        messages: &messages,
        stream: false,
        extras: &extras,
        router: Some(&router as &dyn RouterAnswers),
        logging: None,
    };
    let answer = steps
        .complete(&context, &call)
        .await
        .expect("the router answers");
    let QueryAnswer::Response(parsed) = answer else {
        panic!("a response body is a model answer");
    };
    let routed_message = parsed.choices[0]
        .message
        .as_ref()
        .expect("the router answer keeps a message");
    assert_eq!(
        routed_message.fields.get("content"),
        Some(&json(r#""routed""#))
    );
    assert!(lock(&stubs.completion.requests).is_empty());
    let request = lock(&router.requests)
        .pop()
        .expect("the router saw the request");
    assert_eq!(
        request.get("model"),
        Some(&Json::Text(String::from("gpt-4o")))
    );
    assert_eq!(request.get("stream"), Some(&Json::Bool(false)));
    assert_eq!(request.get("temperature"), Some(&json("0.5")));
}

#[tokio::test]
async fn complete_returns_a_router_stream() {
    let stubs = stubs();
    let steps = stubs.steps();
    let context = context();
    let messages = vec![json(r#"{"role":"user","content":"what"}"#)];
    let extras = JsonObject::new();
    let router = RouterStreamFake;
    let call = CompletionStepCall {
        model: "gpt-4o",
        messages: &messages,
        stream: true,
        extras: &extras,
        router: Some(&router as &dyn RouterAnswers),
        logging: None,
    };
    let answer = steps
        .complete(&context, &call)
        .await
        .expect("the router streams");
    assert!(matches!(answer, QueryAnswer::RouterStream(_)));
    assert!(lock(&stubs.completion.requests).is_empty());
}

#[tokio::test]
async fn complete_maps_a_router_error_to_a_step_error() {
    let stubs = stubs();
    let steps = stubs.steps();
    let context = context();
    let messages = vec![json(r#"{"role":"user","content":"what"}"#)];
    let extras = JsonObject::new();
    let refusal = RouterRefusal {
        class: ErrorClass::Unclassified(Box::new(ErrorContext {
            message: String::from("router exploded"),
            model: None,
            provider: None,
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        })),
    };
    let call = CompletionStepCall {
        model: "gpt-4o",
        messages: &messages,
        stream: false,
        extras: &extras,
        router: Some(&refusal as &dyn RouterAnswers),
        logging: None,
    };
    let Err(error) = steps.complete(&context, &call).await else {
        panic!("the router refuses");
    };
    assert!(matches!(
        error,
        RagQueryError::Step {
            class: ErrorClass::Unclassified(_)
        }
    ));
    assert!(lock(&stubs.completion.requests).is_empty());
}

#[test]
fn add_extra_cost_records_the_cost_on_the_call_log() {
    let logging = logging_handle();
    let stubs = stubs();
    let steps = stubs.steps();
    steps.add_extra_cost(Some(&logging), Decimal::new(5, 1));
    let state = logging.state.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        state.model_call_details.get("additional_response_cost"),
        Some(&json("0.5"))
    );
}
