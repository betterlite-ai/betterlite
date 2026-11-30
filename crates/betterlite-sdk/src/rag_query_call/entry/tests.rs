#![cfg(test)]

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::token_cost::GenericCostResult;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use rust_decimal::Decimal;
use uuid::Uuid;

use crate::call_wrapper::state::LoggingHandle;
use crate::rag_query_call::entry::{QueryCall, aquery};
use crate::rag_query_call::error::RagQueryError;
use crate::rag_query_call::pipeline::{
    CompletionStepCall, QueryAnswer, QueryRequest, QuerySteps, RerankStepCall, SearchStepCall,
};

const SEARCH: &str = r#"{"object":"vector_store.search_results.page","data":[]}"#;

struct SearchOnly {
    failure: Mutex<Option<RagQueryError>>,
    response: VectorStoreSearchResponse,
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

fn redactor() -> Redactor {
    Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the default redactor compiles")
}

fn context() -> CallContext<'static> {
    CallContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::new_v4,
        deadline: None,
        privacy: false,
    })
}

fn request(messages: &str) -> QueryRequest {
    QueryRequest {
        model: String::from("gpt-4o"),
        messages: json(messages),
        retrieval_config: object(
            r#"{"vector_store_id":"vs","custom_llm_provider":"custom_store"}"#,
        ),
        rerank: None,
        stream: false,
        vector_store_params: None,
        extras: JsonObject::new(),
        router: None,
        logging: None,
    }
}

fn steps(failure: Option<RagQueryError>) -> SearchOnly {
    SearchOnly {
        failure: Mutex::new(failure),
        response: serde_json::from_str(SEARCH).expect("the fixture is a search response"),
    }
}

fn store_class(status: Option<u16>) -> ErrorClass {
    dispatch(
        &DispatchInput::Raw(Box::new(RawException {
            model: String::from("gpt-4o"),
            custom_llm_provider: String::from("custom_store"),
            error_str: String::from("the store broke"),
            status_code: status,
            status_code_is_synthesized: false,
            message: None,
            body: None,
            exception_type: String::from("Exception"),
        })),
        &redactor(),
    )
}

#[async_trait]
impl QuerySteps for SearchOnly {
    async fn search(
        &self,
        _context: &CallContext<'_, (), ()>,
        _call: &SearchStepCall<'_>,
    ) -> Result<VectorStoreSearchResponse, RagQueryError> {
        match lock(&self.failure).take() {
            Some(error) => Err(error),
            None => Ok(self.response.clone()),
        }
    }

    fn search_cost(
        &self,
        _provider: &str,
        _model: Option<&str>,
        _response: &VectorStoreSearchResponse,
    ) -> Option<GenericCostResult> {
        None
    }

    async fn rerank(
        &self,
        _context: &CallContext<'_, (), ()>,
        _call: &RerankStepCall<'_>,
    ) -> Result<RerankResponse, RagQueryError> {
        panic!("the pipeline does not rerank in these tests")
    }

    async fn complete(
        &self,
        _context: &CallContext<'_, (), ()>,
        _call: &CompletionStepCall<'_>,
    ) -> Result<QueryAnswer, RagQueryError> {
        panic!("the pipeline does not complete in these tests")
    }

    fn add_extra_cost(&self, _logging: Option<&LoggingHandle>, _cost: Decimal) {
        panic!("the pipeline does not bill these failures")
    }
}

#[tokio::test]
async fn mapped_error_no_query_keeps_the_request_model_and_raw_provider() {
    let scripted = steps(None);
    let ctx = context();
    let redacted = redactor();
    let request = request(r#"[{"role":"user","content":""}]"#);
    let call = QueryCall {
        steps: &scripted,
        context: &ctx,
        redactor: &redacted,
    };
    let Err(raised) = aquery(request, call).await else {
        panic!("an empty query fails");
    };
    assert!(matches!(raised.error, RagQueryError::NoQuery));
    let ErrorClass::ApiConnection(details) = &raised.class else {
        panic!("an unmapped provider error becomes the catchall class");
    };
    assert_eq!(details.model.as_deref(), Some("gpt-4o"));
    assert_eq!(details.provider.as_deref(), Some("custom_store"));
    assert!(class_message(&raised.class).contains("No query found in messages for RAG query"));
}

#[tokio::test]
async fn mapped_error_step_class_is_returned_unchanged() {
    let class = store_class(Some(500));
    let scripted = steps(Some(RagQueryError::Step {
        class: class.clone(),
    }));
    let ctx = context();
    let redacted = redactor();
    let call = QueryCall {
        steps: &scripted,
        context: &ctx,
        redactor: &redacted,
    };
    let Err(raised) = aquery(request(r#"[{"role":"user","content":"what"}]"#), call).await else {
        panic!("the failing search stops the query");
    };
    assert!(matches!(raised.error, RagQueryError::Step { .. }));
    assert_eq!(raised.class, class);
}

#[tokio::test]
async fn mapped_error_null_data_is_mapped_from_the_typed_error() {
    let mut scripted = steps(None);
    scripted.response =
        serde_json::from_str(r#"{"data":null}"#).expect("the fixture is a search response");
    let ctx = context();
    let redacted = redactor();
    let call = QueryCall {
        steps: &scripted,
        context: &ctx,
        redactor: &redacted,
    };
    let Err(raised) = aquery(request(r#"[{"role":"user","content":"what"}]"#), call).await else {
        panic!("a null data list fails");
    };
    assert!(matches!(
        raised.error,
        RagQueryError::NullList { field: "data" }
    ));
    assert!(class_message(&raised.class).contains("`data` is null where a list is required"));
    let ErrorClass::ApiConnection(details) = &raised.class else {
        panic!("an unmapped provider error becomes the catchall class");
    };
    assert_eq!(details.provider.as_deref(), Some("custom_store"));
}
