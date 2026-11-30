use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_fields::decimal_lexeme::parse_decimal_lexeme;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use rust_decimal::Decimal;

use crate::call_wrapper::state::LoggingHandle;
use crate::rag_query_call::chunks;
use crate::rag_query_call::error::RagQueryError;
use crate::rag_query_call::pipeline::{QueryAnswer, QuerySteps};

const HIDDEN_PARAMS_KEY: &str = "_hidden_params";
const RESPONSE_COST_KEY: &str = "response_cost";

// The internal calls the answer's cost covers: the search, the rerank and where extra cost goes.
pub(super) struct SubCalls<'call> {
    pub(super) search: &'call VectorStoreSearchResponse,
    pub(super) rerank: Option<&'call RerankResponse>,
    pub(super) cost: Decimal,
    pub(super) logging: Option<&'call LoggingHandle>,
}

pub(super) fn settle<Metadata, Client>(
    steps: &dyn QuerySteps<Metadata, Client>,
    answer: QueryAnswer,
    stream: bool,
    sub_calls: &SubCalls<'_>,
) -> Result<QueryAnswer, RagQueryError>
where
    Metadata: Sync,
    Client: Sync,
{
    match answer {
        QueryAnswer::Response(mut model_answer) if !stream => {
            chunks::add_search_results_to_response(
                &mut model_answer,
                sub_calls.search,
                sub_calls.rerank,
            )?;
            fold_response_cost(&mut model_answer.fields, sub_calls.cost)?;
            Ok(QueryAnswer::Response(model_answer))
        }
        QueryAnswer::Response(model_answer) => Ok(bill_stream(
            steps,
            QueryAnswer::Response(model_answer),
            sub_calls,
        )),
        QueryAnswer::ChatStream(chat_stream) => Ok(bill_stream(
            steps,
            QueryAnswer::ChatStream(chat_stream),
            sub_calls,
        )),
        QueryAnswer::RouterStream(router_stream) => Ok(bill_stream(
            steps,
            QueryAnswer::RouterStream(router_stream),
            sub_calls,
        )),
        QueryAnswer::ResponsesStream(body) => Ok(bill_stream(
            steps,
            QueryAnswer::ResponsesStream(body),
            sub_calls,
        )),
    }
}

fn bill_stream<Metadata, Client>(
    steps: &dyn QuerySteps<Metadata, Client>,
    answer: QueryAnswer,
    sub_calls: &SubCalls<'_>,
) -> QueryAnswer
where
    Metadata: Sync,
    Client: Sync,
{
    if sub_calls.cost > Decimal::ZERO {
        steps.add_extra_cost(sub_calls.logging, sub_calls.cost);
    }
    answer
}

fn fold_response_cost(fields: &mut JsonObject, cost: Decimal) -> Result<(), RagQueryError> {
    if cost <= Decimal::ZERO {
        return Ok(());
    }
    let Some(Json::Object(hidden)) = fields.get_mut(HIDDEN_PARAMS_KEY) else {
        return Ok(());
    };
    let Some(value) = hidden.get(RESPONSE_COST_KEY) else {
        return Ok(());
    };
    if matches!(value, Json::Null) {
        return Ok(());
    }
    let current = decimal_cost(value)?;
    let Some(total) = current.checked_add(cost) else {
        return Err(RagQueryError::CostOverflow);
    };
    hidden.insert(String::from(RESPONSE_COST_KEY), decimal_json(total));
    Ok(())
}

pub(super) fn rerank_cost(response: &RerankResponse) -> Result<Decimal, RagQueryError> {
    match response.hidden_params.get(RESPONSE_COST_KEY) {
        None => Ok(Decimal::ZERO),
        Some(cost) => decimal_cost(cost),
    }
}

fn decimal_cost(value: &Json) -> Result<Decimal, RagQueryError> {
    match value {
        Json::Number(number) => {
            parse_decimal_lexeme(&number.to_string()).map_err(|_error| RagQueryError::Field {
                field: RESPONSE_COST_KEY,
                expected: "a number",
            })
        }
        Json::Null => Ok(Decimal::ZERO),
        Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => {
            Err(RagQueryError::Field {
                field: RESPONSE_COST_KEY,
                expected: "a number",
            })
        }
    }
}
