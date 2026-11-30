mod convert;
pub(crate) mod error;
mod native;
mod seams;
mod session;
mod source;
use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_core::api::vector_search_execution::config::{Params, SearchQuery};
use betterlite_core::api::vector_store_search::error::{SdkRaise, VectorStoreSearchError, failure};
use betterlite_core::api::vector_store_search::service::Entry;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::rag_query_call::pipeline::SearchStepCall;
use betterlite_sdk::rag_query_call::pipeline::native::VectorStoreSearch;
use pyo3::prelude::*;
use serde::de::DeserializeOwned;
use serde_json::Number;

use self::convert::SearchWire;
use self::native::NativeVectorSearchSession;
use self::session::Pending;
pub(crate) use self::session::{SessionCore, SystemClock, SystemIds};

// The vector store create/search session and the exception every failed call of it carries.
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    error::register(module)?;
    module.add_class::<NativeVectorSearchSession>()?;
    Ok(())
}
// The search leg of a RAG query: litellm.vector_stores.asearch over one Python session's settings.
pub(crate) struct RagSearcher {
    pub(crate) core: SessionCore,
}
#[async_trait]
impl VectorStoreSearch for RagSearcher {
    #[cfg_attr(test, mutants::skip)]
    async fn search(
        &self,
        call: &SearchStepCall<'_>,
    ) -> Result<VectorStoreSearchResponse, ErrorClass> {
        let wire = Self::wire(call)?;
        match self.core.run(Pending::Search(wire)).await {
            Ok(body) => serde_json::to_value(&body)
                .map_err(|error| plain_error(&error.to_string()))
                .and_then(|value| {
                    serde_json::from_value(value).map_err(|error| plain_error(&error.to_string()))
                }),
            Err(error) => Err(self.class_of(&error, call.custom_llm_provider.unwrap_or_default())),
        }
    }
}
impl RagSearcher {
    // asearch's named optionals and HTTP extras beside the caller's leftovers, which travel as provider params
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn wire(call: &SearchStepCall<'_>) -> Result<SearchWire, ErrorClass> {
        let provider = call.custom_llm_provider.unwrap_or_default();
        let mut optional = Params::new();
        let mut kwargs = Params::new();
        let mut extra_headers: Option<BTreeMap<String, String>> = None;
        let mut extra_body: Option<Params> = None;
        let mut timeout: Option<f64> = None;
        for (name, value) in &call.params.fields {
            match name.as_str() {
                "filters" | "ranking_options" | "rewrite_query" => {
                    optional.insert(name.clone(), value.clone());
                }
                "extra_headers" => extra_headers = extra(value, name, provider)?,
                "extra_body" => extra_body = extra(value, name, provider)?,
                "timeout" => timeout = extra(value, name, provider)?,
                _ => {
                    kwargs.insert(name.clone(), value.clone());
                }
            }
        }
        if let Some(limit) = call.max_num_results {
            optional.insert(
                String::from("max_num_results"),
                Json::Number(Number::from(limit)),
            );
        }
        Ok(SearchWire {
            vector_store_id: call.vector_store_id.to_owned(),
            query: SearchQuery::Text(call.query.to_owned()),
            optional,
            kwargs,
            extra_headers,
            extra_body,
            timeout,
            custom_llm_provider: call.custom_llm_provider.map(str::to_owned),
            entry: Some(Entry::Asynchronous),
        })
    }
    // the search's own failure as exception_type builds it, kept as the class the query pipeline raises
    #[cfg_attr(test, mutants::skip)]
    fn class_of(&self, error: &VectorStoreSearchError, provider: &str) -> ErrorClass {
        let (kind, status, message) = match failure(error, &self.core.redactor) {
            SdkRaise::Exception(sdk) => (sdk.class, Some(sdk.status), sdk.message),
            SdkRaise::TypeError(refusal) => (String::from("TypeError"), None, refusal.message),
        };
        dispatch(
            &DispatchInput::Raw(Box::new(RawException {
                model: String::new(),
                custom_llm_provider: provider.to_owned(),
                error_str: message.clone(),
                status_code: status,
                status_code_is_synthesized: false,
                message: Some(message),
                body: None,
                exception_type: kind,
            })),
            &self.core.redactor,
        )
    }
}
// the caller's extra as its declared type; null keeps the default, and another type is a 400 naming the field
#[cfg_attr(test, mutants::skip)]
fn extra<T>(value: &Json, name: &str, provider: &str) -> Result<Option<T>, ErrorClass>
where
    T: DeserializeOwned,
{
    if matches!(value, Json::Null) {
        return Ok(None);
    }
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map(Some)
        .map_err(|_error| field_error(name, provider))
}
// a request value the caller's own type rejects: a 400 with the field named, as docs/compatibility.md asks
fn field_error(name: &str, provider: &str) -> ErrorClass {
    let message = format!("the {name} field does not hold its declared type");
    let mut details = ResponseDetails::for_provider(message, None, provider);
    details.body_param = Some(name.to_owned());
    ErrorClass::BadRequest(Box::new(details))
}
