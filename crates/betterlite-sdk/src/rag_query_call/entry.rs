use betterlite_context::call_context::CallContext;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;

use crate::rag_query_call::error::RagQueryError;
use crate::rag_query_call::pipeline::{QueryAnswer, QueryRequest, QuerySteps, run_query};

mod tests;

pub struct QueryCall<'call, Metadata = (), Client = ()> {
    pub steps: &'call dyn QuerySteps<Metadata, Client>,
    pub context: &'call CallContext<'call, Metadata, Client>,
    pub redactor: &'call Redactor,
}

#[derive(Debug)]
pub struct RaisedQueryError {
    pub error: RagQueryError,
    pub class: ErrorClass,
}

// aquery: run the pipeline and map its failure once, as the shared dispatch does for every call.
pub async fn aquery<Metadata, Client>(
    request: QueryRequest,
    call: QueryCall<'_, Metadata, Client>,
) -> Result<QueryAnswer, RaisedQueryError>
where
    Metadata: Sync,
    Client: Sync,
{
    let model = request.model.clone();
    let provider = match request.retrieval_config.get("custom_llm_provider") {
        Some(Json::Text(provider)) => provider.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => String::new(),
    };
    match run_query(call.steps, call.context, request).await {
        Ok(answer) => Ok(answer),
        Err(error) => {
            let class = match &error {
                RagQueryError::Step { class } => {
                    dispatch(&DispatchInput::Mapped(class.clone()), call.redactor)
                }
                local @ (RagQueryError::NoQuery
                | RagQueryError::MissingField(_)
                | RagQueryError::Field { .. }
                | RagQueryError::CostOverflow
                | RagQueryError::Encode(_)
                | RagQueryError::NullList { .. }
                | RagQueryError::DuplicateArgument(_)
                | RagQueryError::RerankIndex { .. }) => dispatch(
                    &DispatchInput::Raw(Box::new(local_exception(local, &model, &provider))),
                    call.redactor,
                ),
            };
            Err(RaisedQueryError { error, class })
        }
    }
}

fn local_exception(error: &RagQueryError, model: &str, provider: &str) -> RawException {
    let exception_type = match error {
        RagQueryError::NoQuery
        | RagQueryError::Field { .. }
        | RagQueryError::CostOverflow
        | RagQueryError::Encode(_)
        | RagQueryError::Step { .. } => "ValueError",
        RagQueryError::MissingField(_) => "KeyError",
        RagQueryError::NullList { .. } | RagQueryError::DuplicateArgument(_) => "TypeError",
        RagQueryError::RerankIndex { .. } => "IndexError",
    };
    RawException {
        model: model.to_owned(),
        custom_llm_provider: provider.to_owned(),
        error_str: error.to_string(),
        status_code: None,
        status_code_is_synthesized: false,
        message: None,
        body: None,
        exception_type: String::from(exception_type),
    }
}
