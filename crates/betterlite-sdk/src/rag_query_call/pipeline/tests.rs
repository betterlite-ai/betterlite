#![cfg(test)]

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use betterlite_context::call_context::{BillingPolicy, CallContext, CallInputs, CallState};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::token_cost::GenericCostResult;
use betterlite_openai::api::rerank_contracts::records::{RerankDocument, RerankResponse};
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use rust_decimal::Decimal;
use uuid::Uuid;

use crate::call_setup::RequestMap;
use crate::call_setup::correlation::ChatStream;
use crate::call_wrapper::state::LoggingHandle;
use crate::rag_query_call::chunks::ModelAnswer;
use crate::rag_query_call::error::RagQueryError;
use crate::rag_query_call::params::SearchParams;
use crate::rag_query_call::pipeline::native::RouterAnswers;
use crate::rag_query_call::pipeline::{
    CompletionStepCall, QueryAnswer, QueryRequest, QuerySteps, RerankStepCall, SearchStepCall,
    run_query,
};
use crate::router_completion::types::{AsyncAnswer, RouterError};

const SEARCH: &str = r#"{"object":"vector_store.search_results.page","data":[{"content":[{"type":"text","text":"alpha"}]}]}"#;
const THREE_HITS: &str = r#"{"data":[{"content":[{"type":"text","text":"a"}]},{"content":[{"type":"text","text":"b"}]},{"content":[{"type":"text","text":"c"}]}]}"#;
const RERANK_EMPTY: &str = r#"{"id":"rerank-1","results":[]}"#;
const RERANK_ORDERED: &str = r#"{"id":"rerank-1","results":[{"index":2,"relevance_score":0.9},{"index":0,"relevance_score":0.8}]}"#;
const ANSWER: &str = r#"{"id":"chat-1","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"hi"}}]}"#;
const PRICED: &str = r#"{"id":"chat-1","_hidden_params":{"response_cost":1.0},"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"hi"}}]}"#;
const LAST_MESSAGE: &str = r#"[{"role":"user","content":"what is this"}]"#;

#[derive(Clone)]
struct RecordedSearch {
    vector_store_id: String,
    query: String,
    max_num_results: Option<i64>,
    custom_llm_provider: Option<String>,
    params: SearchParams,
    state: CallState,
}

#[derive(Clone)]
struct RecordedCost {
    provider: String,
    model: Option<String>,
}

#[derive(Clone)]
struct RecordedRerank {
    model: String,
    query: String,
    documents: Vec<RerankDocument>,
    top_n: Option<i64>,
    state: CallState,
}

#[derive(Clone)]
struct RecordedCompletion {
    messages: Vec<Json>,
    state: CallState,
    router: bool,
    logging: bool,
}

#[derive(Clone, Default)]
struct Recordings {
    search: Option<RecordedSearch>,
    cost: Option<RecordedCost>,
    rerank: Option<RecordedRerank>,
    complete: Option<RecordedCompletion>,
    extra_cost: Option<Decimal>,
    extra_cost_logging: bool,
}

struct FakeSteps {
    search: VectorStoreSearchResponse,
    rerank: RerankResponse,
    answer: Mutex<Option<QueryAnswer>>,
    cost: Option<GenericCostResult>,
    recorded: Mutex<Recordings>,
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

fn json(source: &str) -> Json {
    serde_json::from_str(source).expect("the fixture is JSON")
}

fn object(source: &str) -> JsonObject {
    serde_json::from_str(source).expect("the fixture is an object")
}

fn search(source: &str) -> VectorStoreSearchResponse {
    serde_json::from_str(source).expect("the fixture is a search response")
}

fn rerank(source: &str) -> RerankResponse {
    serde_json::from_str(source).expect("the fixture is a rerank response")
}

fn answer(source: &str) -> ModelAnswer {
    ModelAnswer::parse(&json(source)).expect("the fixture is a model answer")
}

fn priced_cost(prompt: Decimal, completion: Decimal) -> GenericCostResult {
    GenericCostResult {
        prompt_cost: prompt,
        completion_cost: completion,
    }
}

fn shell(answer: QueryAnswer) -> FakeSteps {
    FakeSteps {
        search: search(SEARCH),
        rerank: rerank(RERANK_EMPTY),
        answer: Mutex::new(Some(answer)),
        cost: Some(priced_cost(Decimal::new(5, 1), Decimal::new(25, 2))),
        recorded: Mutex::new(Recordings::default()),
    }
}

fn steps(source: &str) -> FakeSteps {
    shell(QueryAnswer::Response(answer(source)))
}

fn request(messages: &str) -> QueryRequest {
    QueryRequest {
        model: String::from("gpt-4o"),
        messages: json(messages),
        retrieval_config: object(r#"{"vector_store_id":"vs"}"#),
        rerank: None,
        stream: false,
        vector_store_params: None,
        extras: JsonObject::new(),
        router: None,
        logging: None,
    }
}

fn context() -> CallContext<'static> {
    CallContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::new_v4,
        deadline: None,
        privacy: false,
    })
}

pub(crate) fn logging_handle() -> LoggingHandle {
    let init: LoggingInit = serde_json::from_str(
        r#"{"model":"gpt-4o","call_type":"acompletion","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"b3461"}"#,
    )
    .expect("the logging fixture parses");
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the default redactor compiles");
    let mut session = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut session,
        settings: CorrelationSettings::default(),
    };
    let state = LoggingState::new(
        init,
        setup,
        &redactor,
        || String::from("trace-1"),
        || Duration::ZERO,
    )
    .expect("the logging state builds");
    LoggingHandle {
        state: Arc::new(Mutex::new(state)),
        correlation: Arc::new(Mutex::new(CorrelationContext::default())),
        deferred: Arc::new(Mutex::new(None)),
    }
}

struct RouterUnused;

#[async_trait]
impl RouterAnswers for RouterUnused {
    async fn answer(&self, _request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        panic!("the script keeps its own answer")
    }
}

async fn run(scripted: &FakeSteps, request: QueryRequest) -> QueryAnswer {
    run_query(scripted, &context(), request)
        .await
        .expect("the pipeline succeeds")
}

fn model_answer(answer: QueryAnswer) -> ModelAnswer {
    match answer {
        QueryAnswer::Response(parsed) => parsed,
        QueryAnswer::ChatStream(_)
        | QueryAnswer::RouterStream(_)
        | QueryAnswer::ResponsesStream(_) => panic!("the pipeline returned a stream"),
    }
}

fn hidden_cost(answer: &ModelAnswer) -> Option<&Json> {
    let Json::Object(hidden) = answer.fields.get("_hidden_params")? else {
        return None;
    };
    hidden.get("response_cost")
}

fn message_fields(answer: &ModelAnswer, index: usize) -> &JsonObject {
    let message = answer.choices[index]
        .message
        .as_ref()
        .expect("the fixture keeps a message");
    &message.fields
}

fn completion_messages(scripted: &FakeSteps) -> Vec<Json> {
    let recorded = lock(&scripted.recorded);
    recorded
        .complete
        .as_ref()
        .expect("the pipeline completed")
        .messages
        .clone()
}

fn message_list(source: &str) -> Vec<Json> {
    serde_json::from_str(source).expect("the fixture is a message list")
}

#[async_trait]
impl QuerySteps for FakeSteps {
    async fn search(
        &self,
        context: &CallContext<'_, (), ()>,
        call: &SearchStepCall<'_>,
    ) -> Result<VectorStoreSearchResponse, RagQueryError> {
        let found = self.search.clone();
        let state = *context.view().state;
        let mut recorded = lock(&self.recorded);
        recorded.search = Some(RecordedSearch {
            vector_store_id: call.vector_store_id.to_owned(),
            query: call.query.to_owned(),
            max_num_results: call.max_num_results,
            custom_llm_provider: call.custom_llm_provider.map(str::to_owned),
            params: call.params.clone(),
            state,
        });
        drop(recorded);
        Ok(found)
    }

    fn search_cost(
        &self,
        provider: &str,
        model: Option<&str>,
        _response: &VectorStoreSearchResponse,
    ) -> Option<GenericCostResult> {
        let mut recorded = lock(&self.recorded);
        recorded.cost = Some(RecordedCost {
            provider: provider.to_owned(),
            model: model.map(str::to_owned),
        });
        drop(recorded);
        self.cost
    }

    async fn rerank(
        &self,
        context: &CallContext<'_, (), ()>,
        call: &RerankStepCall<'_>,
    ) -> Result<RerankResponse, RagQueryError> {
        let sent = self.rerank.clone();
        lock(&self.recorded).rerank = Some(RecordedRerank {
            model: call.model.to_owned(),
            query: call.query.to_owned(),
            documents: call.documents.clone(),
            top_n: call.top_n,
            state: *context.view().state,
        });
        Ok(sent)
    }

    async fn complete(
        &self,
        context: &CallContext<'_, (), ()>,
        call: &CompletionStepCall<'_>,
    ) -> Result<QueryAnswer, RagQueryError> {
        let mut recorded = lock(&self.recorded);
        recorded.complete = Some(RecordedCompletion {
            messages: call.messages.to_vec(),
            state: *context.view().state,
            router: call.router.is_some(),
            logging: call.logging.is_some(),
        });
        drop(recorded);
        let Some(answer) = lock(&self.answer).take() else {
            panic!("the script keeps one answer");
        };
        Ok(answer)
    }

    fn add_extra_cost(&self, logging: Option<&LoggingHandle>, cost: Decimal) {
        let mut recorded = lock(&self.recorded);
        recorded.extra_cost = Some(cost);
        recorded.extra_cost_logging = logging.is_some();
    }
}

#[tokio::test]
async fn query_without_a_query_does_not_search() {
    let scripted = steps(ANSWER);
    let request = request(r#"[{"role":"user","content":""}]"#);
    let Err(error) = run_query(&scripted, &context(), request).await else {
        panic!("an empty query fails");
    };
    assert_eq!(
        error.to_string(),
        "No query found in messages for RAG query"
    );
    assert!(lock(&scripted.recorded).search.is_none());
}

#[tokio::test]
async fn query_without_a_message_list_is_a_field_error() {
    let scripted = steps(ANSWER);
    let Err(error) = run_query(&scripted, &context(), request("5")).await else {
        panic!("a non-list messages field fails");
    };
    assert!(matches!(
        error,
        RagQueryError::Field {
            field: "messages",
            ..
        }
    ));
    assert!(lock(&scripted.recorded).search.is_none());
}

#[tokio::test]
async fn search_defaults_top_k_and_provider_when_absent() {
    let scripted = steps(ANSWER);
    run(&scripted, request(LAST_MESSAGE)).await;
    let recorded = lock(&scripted.recorded).clone();
    let searched = recorded.search.as_ref().expect("the pipeline searched");
    assert_eq!(searched.max_num_results, Some(10));
    assert_eq!(searched.custom_llm_provider.as_deref(), Some("openai"));
}

#[tokio::test]
async fn search_passes_explicit_null_top_k_and_provider() {
    let scripted = steps(ANSWER);
    let mut request = request(LAST_MESSAGE);
    request.retrieval_config =
        object(r#"{"vector_store_id":"vs","top_k":null,"custom_llm_provider":null}"#);
    run(&scripted, request).await;
    let recorded = lock(&scripted.recorded).clone();
    let searched = recorded.search.as_ref().expect("the pipeline searched");
    assert_eq!(searched.max_num_results, None);
    assert_eq!(searched.custom_llm_provider, None);
}

#[tokio::test]
async fn search_uses_the_configured_top_k_and_provider() {
    let scripted = steps(ANSWER);
    let mut request = request(LAST_MESSAGE);
    request.retrieval_config =
        object(r#"{"vector_store_id":"store-9","top_k":3,"custom_llm_provider":"bedrock"}"#);
    run(&scripted, request).await;
    let recorded = lock(&scripted.recorded).clone();
    let searched = recorded.search.as_ref().expect("the pipeline searched");
    assert_eq!(searched.vector_store_id, "store-9");
    assert_eq!(searched.query, "what is this");
    assert_eq!(searched.max_num_results, Some(3));
    assert_eq!(searched.custom_llm_provider.as_deref(), Some("bedrock"));
}

#[tokio::test]
async fn search_forwards_the_merged_params() {
    let scripted = steps(ANSWER);
    let mut request = request(LAST_MESSAGE);
    request.retrieval_config = object(r#"{"vector_store_id":"vs","aws_region_name":"us-east-1"}"#);
    request.extras = object(r#"{"temperature":0.5}"#);
    request.vector_store_params = Some(object(r#"{"api_key":"secret","query":"other"}"#));
    run(&scripted, request).await;
    let recorded = lock(&scripted.recorded).clone();
    let searched = recorded.search.as_ref().expect("the pipeline searched");
    let expected: SearchParams = SearchParams {
        fields: serde_json::from_str(
            r#"{"aws_region_name":"us-east-1","temperature":0.5,"api_key":"secret"}"#,
        )
        .expect("the expected params are JSON"),
    };
    assert_eq!(searched.params, expected);
}

#[tokio::test]
async fn cost_sums_both_numbers_of_the_vector_store_cost() {
    let scripted = steps(PRICED);
    let parsed = model_answer(run(&scripted, request(LAST_MESSAGE)).await);
    assert_eq!(hidden_cost(&parsed), Some(&json("1.75")));
}

#[tokio::test]
async fn cost_is_zero_when_the_lookup_fails() {
    let mut scripted = steps(PRICED);
    scripted.cost = None;
    let parsed = model_answer(run(&scripted, request(LAST_MESSAGE)).await);
    assert_eq!(hidden_cost(&parsed), Some(&json("1.0")));
}

#[tokio::test]
async fn cost_is_zero_for_an_explicit_null_provider() {
    let scripted = steps(PRICED);
    let mut request = request(LAST_MESSAGE);
    request.retrieval_config = object(r#"{"vector_store_id":"vs","custom_llm_provider":null}"#);
    let parsed = model_answer(run(&scripted, request).await);
    assert_eq!(hidden_cost(&parsed), Some(&json("1.0")));
    assert!(lock(&scripted.recorded).cost.is_none());
}

#[tokio::test]
async fn cost_uses_the_provider_as_model_only_with_a_slash() {
    let slashed = steps(PRICED);
    let mut slashed_request = request(LAST_MESSAGE);
    slashed_request.retrieval_config =
        object(r#"{"vector_store_id":"vs","custom_llm_provider":"openai/gpt-4o"}"#);
    run(&slashed, slashed_request).await;
    let slashed_recorded = lock(&slashed.recorded).clone();
    let slashed_cost = slashed_recorded
        .cost
        .as_ref()
        .expect("the pipeline priced the search");
    assert_eq!(slashed_cost.provider, "openai/gpt-4o");
    assert_eq!(slashed_cost.model.as_deref(), Some("openai/gpt-4o"));

    let plain = steps(PRICED);
    let mut plain_request = request(LAST_MESSAGE);
    plain_request.retrieval_config =
        object(r#"{"vector_store_id":"vs","custom_llm_provider":"openai"}"#);
    run(&plain, plain_request).await;
    let plain_recorded = lock(&plain.recorded).clone();
    let plain_cost = plain_recorded
        .cost
        .as_ref()
        .expect("the pipeline priced the search");
    assert_eq!(plain_cost.provider, "openai");
    assert_eq!(plain_cost.model, None);

    let defaulted = steps(PRICED);
    run(&defaulted, request(LAST_MESSAGE)).await;
    let defaulted_recorded = lock(&defaulted.recorded).clone();
    let defaulted_cost = defaulted_recorded
        .cost
        .as_ref()
        .expect("the pipeline priced the search");
    assert_eq!(defaulted_cost.provider, "openai");
    assert_eq!(defaulted_cost.model, None);
}

#[tokio::test]
async fn rerank_runs_when_enabled_with_documents() {
    let scripted = steps(ANSWER);
    let mut request = request(LAST_MESSAGE);
    request.rerank = Some(object(r#"{"enabled":true,"model":"rerank-1"}"#));
    run(&scripted, request).await;
    let recorded = lock(&scripted.recorded).clone();
    let reranked = recorded.rerank.as_ref().expect("the pipeline reranked");
    assert_eq!(reranked.model, "rerank-1");
    assert_eq!(reranked.query, "what is this");
    assert_eq!(reranked.top_n, Some(5));
    assert_eq!(
        reranked.documents,
        vec![RerankDocument::Text(String::from("alpha"))]
    );
}

#[tokio::test]
async fn rerank_uses_the_configured_top_n() {
    let scripted = steps(ANSWER);
    let mut request = request(LAST_MESSAGE);
    request.rerank = Some(object(r#"{"enabled":true,"model":"rerank-1","top_n":2}"#));
    run(&scripted, request).await;
    let recorded = lock(&scripted.recorded).clone();
    let reranked = recorded.rerank.as_ref().expect("the pipeline reranked");
    assert_eq!(reranked.top_n, Some(2));
}

#[tokio::test]
async fn rerank_keeps_an_explicit_null_top_n() {
    let scripted = steps(ANSWER);
    let mut request = request(LAST_MESSAGE);
    request.rerank = Some(object(
        r#"{"enabled":true,"model":"rerank-1","top_n":null}"#,
    ));
    run(&scripted, request).await;
    let recorded = lock(&scripted.recorded).clone();
    let reranked = recorded.rerank.as_ref().expect("the pipeline reranked");
    assert_eq!(reranked.top_n, None);
}

#[tokio::test]
async fn rerank_skipped_when_disabled() {
    let scripted = steps(ANSWER);
    let mut request = request(LAST_MESSAGE);
    request.rerank = Some(object(r#"{"enabled":false,"model":"rerank-1"}"#));
    run(&scripted, request).await;
    assert!(lock(&scripted.recorded).rerank.is_none());
}

#[tokio::test]
async fn rerank_skipped_without_documents() {
    let mut scripted = steps(ANSWER);
    scripted.search = search(r#"{"data":[{"content":[{"type":"image","text":"skip"}]}]}"#);
    let mut request = request(LAST_MESSAGE);
    request.rerank = Some(object(r#"{"enabled":true,"model":"rerank-1"}"#));
    run(&scripted, request).await;
    assert!(lock(&scripted.recorded).rerank.is_none());
}

#[tokio::test]
async fn rerank_missing_model_is_an_error() {
    let scripted = steps(ANSWER);
    let mut request = request(LAST_MESSAGE);
    request.rerank = Some(object(r#"{"enabled":true}"#));
    let Err(error) = run_query(&scripted, &context(), request).await else {
        panic!("a missing rerank model fails");
    };
    assert!(matches!(error, RagQueryError::MissingField("model")));
    assert!(lock(&scripted.recorded).rerank.is_none());
}

#[tokio::test]
async fn rerank_rejects_a_non_string_model() {
    let scripted = steps(ANSWER);
    let mut request = request(LAST_MESSAGE);
    request.rerank = Some(object(r#"{"enabled":true,"model":5}"#));
    let Err(error) = run_query(&scripted, &context(), request).await else {
        panic!("a non-string rerank model fails");
    };
    assert!(matches!(error, RagQueryError::Field { field: "model", .. }));
}

#[tokio::test]
async fn rerank_cost_comes_from_the_hidden_params() {
    let mut scripted = steps(PRICED);
    scripted
        .rerank
        .hidden_params
        .insert(String::from("response_cost"), json("0.5"));
    let mut request = request(LAST_MESSAGE);
    request.rerank = Some(object(r#"{"enabled":true,"model":"rerank-1"}"#));
    let parsed = model_answer(run(&scripted, request).await);
    assert_eq!(hidden_cost(&parsed), Some(&json("2.25")));
}

#[tokio::test]
async fn rerank_cost_absent_or_null_is_zero() {
    let absent = steps(PRICED);
    let mut absent_request = request(LAST_MESSAGE);
    absent_request.rerank = Some(object(r#"{"enabled":true,"model":"rerank-1"}"#));
    let absent_parsed = model_answer(run(&absent, absent_request).await);
    assert_eq!(hidden_cost(&absent_parsed), Some(&json("1.75")));

    let mut null = steps(PRICED);
    null.rerank
        .hidden_params
        .insert(String::from("response_cost"), Json::Null);
    let mut null_request = request(LAST_MESSAGE);
    null_request.rerank = Some(object(r#"{"enabled":true,"model":"rerank-1"}"#));
    let null_parsed = model_answer(run(&null, null_request).await);
    assert_eq!(hidden_cost(&null_parsed), Some(&json("1.75")));
}

#[tokio::test]
async fn rerank_replaces_the_context_with_the_top_hits() {
    let mut scripted = steps(ANSWER);
    scripted.search = search(THREE_HITS);
    scripted.rerank = rerank(RERANK_ORDERED);
    let mut request = request(LAST_MESSAGE);
    request.rerank = Some(object(r#"{"enabled":true,"model":"rerank-1"}"#));
    run(&scripted, request).await;
    assert_eq!(
        completion_messages(&scripted),
        message_list(
            r#"[{"role":"user","content":"Context:\n\nc\n\na\n\n"},{"role":"user","content":"what is this"}]"#
        )
    );
}

#[tokio::test]
async fn rerank_null_results_is_a_null_list() {
    let mut scripted = steps(ANSWER);
    scripted.rerank = rerank(r#"{"results":null}"#);
    let mut request = request(LAST_MESSAGE);
    request.rerank = Some(object(r#"{"enabled":true,"model":"rerank-1"}"#));
    let Err(error) = run_query(&scripted, &context(), request).await else {
        panic!("a null results list fails");
    };
    assert!(matches!(
        error,
        RagQueryError::NullList { field: "results" }
    ));
}

#[tokio::test]
async fn messages_put_the_context_between_earlier_and_last() {
    let scripted = steps(ANSWER);
    run(
        &scripted,
        request(
            r#"[{"role":"system","content":"be brief"},{"role":"user","content":"earlier"},{"role":"user","content":"what is this"}]"#,
        ),
    )
    .await;
    assert_eq!(
        completion_messages(&scripted),
        message_list(
            r#"[{"role":"system","content":"be brief"},{"role":"user","content":"earlier"},{"role":"user","content":"Context:\n\nalpha\n\n"},{"role":"user","content":"what is this"}]"#
        )
    );
}

#[tokio::test]
async fn messages_single_message_gets_the_context_first() {
    let scripted = steps(ANSWER);
    run(&scripted, request(LAST_MESSAGE)).await;
    assert_eq!(
        completion_messages(&scripted),
        message_list(
            r#"[{"role":"user","content":"Context:\n\nalpha\n\n"},{"role":"user","content":"what is this"}]"#
        )
    );
}

#[tokio::test]
async fn billing_folds_the_cost_into_a_finished_answer() {
    let scripted = steps(PRICED);
    let parsed = model_answer(run(&scripted, request(LAST_MESSAGE)).await);
    assert_eq!(hidden_cost(&parsed), Some(&json("1.75")));
    assert!(message_fields(&parsed, 0).contains_key("provider_specific_fields"));
    assert!(lock(&scripted.recorded).extra_cost.is_none());
}

#[tokio::test]
async fn billing_without_a_hidden_cost_drops_the_sub_call_cost() {
    let scripted = steps(ANSWER);
    let parsed = model_answer(run(&scripted, request(LAST_MESSAGE)).await);
    assert!(parsed.fields.get("_hidden_params").is_none());
    assert!(message_fields(&parsed, 0).contains_key("provider_specific_fields"));
    assert!(lock(&scripted.recorded).extra_cost.is_none());
}

#[tokio::test]
async fn billing_hidden_params_without_a_cost_keeps_it_absent() {
    let scripted = steps(
        r#"{"id":"chat-1","_hidden_params":{"litellm_call_id":"x"},"choices":[{"message":{"role":"assistant","content":"hi"}}]}"#,
    );
    let parsed = model_answer(run(&scripted, request(LAST_MESSAGE)).await);
    assert_eq!(hidden_cost(&parsed), None);
    assert!(lock(&scripted.recorded).extra_cost.is_none());
}

#[tokio::test]
async fn billing_null_hidden_cost_stays_null() {
    let scripted = steps(
        r#"{"id":"chat-1","_hidden_params":{"response_cost":null},"choices":[{"message":{"role":"assistant","content":"hi"}}]}"#,
    );
    let parsed = model_answer(run(&scripted, request(LAST_MESSAGE)).await);
    assert_eq!(hidden_cost(&parsed), Some(&Json::Null));
    assert!(lock(&scripted.recorded).extra_cost.is_none());
}

#[tokio::test]
async fn completion_step_call_carries_the_request_router() {
    let scripted = steps(ANSWER);
    let mut request = request(LAST_MESSAGE);
    request.router = Some(Arc::new(RouterUnused));
    run(&scripted, request).await;
    let recorded = lock(&scripted.recorded).clone();
    let completed = recorded.complete.as_ref().expect("the pipeline completed");
    assert!(completed.router);
}

#[tokio::test]
async fn billing_stream_gets_the_extra_cost() {
    let scripted = shell(QueryAnswer::ChatStream(ChatStream {
        model_response: json("{}"),
        json_mode: false,
        converted_from_mock: false,
        additional_headers: JsonObject::new(),
    }));
    let mut request = request(LAST_MESSAGE);
    request.stream = true;
    request.logging = Some(logging_handle());
    let answer = run(&scripted, request).await;
    assert!(matches!(answer, QueryAnswer::ChatStream(_)));
    let recorded = lock(&scripted.recorded).clone();
    assert_eq!(recorded.extra_cost, Some(Decimal::new(75, 2)));
    assert!(recorded.extra_cost_logging);
    let completed = recorded.complete.as_ref().expect("the pipeline completed");
    assert!(completed.logging);
    assert!(!completed.router);
}

#[tokio::test]
async fn billing_stream_flag_on_a_finished_answer_adds_the_extra_cost() {
    let scripted = steps(ANSWER);
    let mut request = request(LAST_MESSAGE);
    request.stream = true;
    let parsed = model_answer(run(&scripted, request).await);
    assert!(!message_fields(&parsed, 0).contains_key("provider_specific_fields"));
    let recorded = lock(&scripted.recorded);
    assert_eq!(recorded.extra_cost, Some(Decimal::new(75, 2)));
}

#[tokio::test]
async fn billing_zero_cost_adds_no_extra_cost() {
    let mut scripted = shell(QueryAnswer::ChatStream(ChatStream {
        model_response: json("{}"),
        json_mode: false,
        converted_from_mock: false,
        additional_headers: JsonObject::new(),
    }));
    scripted.cost = None;
    let mut request = request(LAST_MESSAGE);
    request.stream = true;
    run(&scripted, request).await;
    assert!(lock(&scripted.recorded).extra_cost.is_none());
}

#[tokio::test]
async fn internal_sub_calls_share_one_suppressed_child_context() {
    let scripted = steps(PRICED);
    let root = context();
    let root_state = *root.view().state;
    let mut request = request(LAST_MESSAGE);
    request.stream = true;
    request.rerank = Some(object(r#"{"enabled":true,"model":"rerank-1"}"#));
    run_query(&scripted, &root, request)
        .await
        .expect("the pipeline succeeds");
    let recorded = lock(&scripted.recorded).clone();
    let searched = recorded
        .search
        .as_ref()
        .expect("the pipeline searched")
        .state;
    let reranked = recorded
        .rerank
        .as_ref()
        .expect("the pipeline reranked")
        .state;
    let completed = recorded
        .complete
        .as_ref()
        .expect("the pipeline completed")
        .state;
    assert_eq!(searched, reranked);
    assert_eq!(reranked, completed);
    assert_ne!(searched.id, root_state.id);
    assert_eq!(searched.parent_id, Some(root_state.id));
    assert_eq!(searched.billing, BillingPolicy::Suppress);
    assert_eq!(root_state.billing, BillingPolicy::Include);
    assert!(recorded.extra_cost.is_some());
}
