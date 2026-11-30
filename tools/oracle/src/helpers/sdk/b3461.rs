use betterlite_core::api::response_synthetic_events::python_value::has_content;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_sdk::rag_query_call::chunks::{
    AnswerChoice, ContextChunk, ModelAnswer, add_search_results_to_response, build_context_message,
    extract_documents_from_search, extract_query_from_messages, get_top_chunks_from_rerank,
};
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(tag = "function", rename_all = "snake_case")]
enum Input {
    ExtractQuery {
        messages: Value,
    },
    ContextMessage {
        chunks: Value,
    },
    Documents {
        search: Value,
    },
    TopChunks {
        search: Value,
        rerank: Value,
    },
    AttachResults {
        choices: Value,
        search: Value,
        #[serde(default)]
        rerank: Value,
    },
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            Input::ExtractQuery { messages } => extract_query(messages),
            Input::ContextMessage { chunks } => context_message(chunks),
            Input::Documents { search } => documents(search),
            Input::TopChunks { search, rerank } => top_chunks(search, rerank),
            Input::AttachResults {
                choices,
                search,
                rerank,
            } => attach(choices, search, rerank),
        }
    }
}

fn typed<T: DeserializeOwned>(value: &Value) -> Result<T, Box<HelperError>> {
    serde_json::from_value(value.clone()).or_value_error()
}

fn stored<T: Serialize>(value: &T) -> Result<Value, Box<HelperError>> {
    serde_json::to_value(value).or_value_error()
}

fn extract_query(messages: &Value) -> HelperResult {
    let parsed: Vec<Json> = typed(messages)?;
    Ok(json!({"query": stored(&extract_query_from_messages(&parsed))?}))
}

fn context_message(chunks: &Value) -> HelperResult {
    let parsed: Vec<ContextChunk> = typed(chunks)?;
    Ok(json!({"message": stored(&build_context_message(&parsed))?}))
}

fn documents(search: &Value) -> HelperResult {
    let response: VectorStoreSearchResponse = typed(search)?;
    let found = extract_documents_from_search(&response).or_value_error()?;
    Ok(json!({"documents": stored(&found)?}))
}

fn top_chunks(search: &Value, rerank: &Value) -> HelperResult {
    let response: VectorStoreSearchResponse = typed(search)?;
    let reranked: RerankResponse = typed(rerank)?;
    let found = get_top_chunks_from_rerank(&response, &reranked).or_value_error()?;
    Ok(json!({"chunks": stored(&found)?}))
}

fn attach(choices: &Value, search: &Value, rerank: &Value) -> HelperResult {
    let mut answer = model_answer(choices)?;
    let response: VectorStoreSearchResponse = typed(search)?;
    let reranked = rerank_response(rerank)?;
    add_search_results_to_response(&mut answer, &response, reranked.as_ref()).or_value_error()?;
    let fields: Vec<Value> = answer.choices.iter().map(provider_field).collect();
    Ok(json!({"provider_fields": fields}))
}

fn model_answer(choices: &Value) -> Result<ModelAnswer, Box<HelperError>> {
    let body: Json = typed(&json!({"choices": choices}))?;
    ModelAnswer::parse(&body).or_value_error()
}

// Python's "if rerank_results:" decides the key; a falsy or null response writes none.
fn rerank_response(rerank: &Value) -> Result<Option<RerankResponse>, Box<HelperError>> {
    let declared: Json = typed(rerank)?;
    if !has_content(&declared) {
        return Ok(None);
    }
    Ok(Some(typed(rerank)?))
}

fn provider_field(choice: &AnswerChoice) -> Value {
    let Some(message) = &choice.message else {
        return Value::Null;
    };
    let Some(fields) = message.fields.get("provider_specific_fields") else {
        return Value::Null;
    };
    stored(fields).unwrap_or(Value::Null)
}
