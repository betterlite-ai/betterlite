mod error;
mod operation;
pub mod ports;
mod request;
mod response;
mod tests;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Extension, Path, State};
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{any, post};
use betterlite_prompts::arguments::json::Object;
use serde::Deserialize;

use crate::api::llm_api_exception::LlmApiAnswer;
use crate::model_list::MODEL_INFO_PATH;

use self::operation::Operation;
use self::ports::{GenaiRoutesState, GenerateContentCall, TokenCountRequest};

// FastAPI's {model_name:path} runs to the literal suffix and a model name may carry slashes, so the catch-all takes the rest
const V1BETA_MODELS: &str = "/v1beta/models/{*rest}";
// matchit refuses a catch-all beside the model info route's template, so the unversioned prefix shares it and adds a tail
const MODELS_NESTED: &str = "/models/{model_id}/{*rest}";

// the templates' captures: the v1beta catch-all fills rest, the model info template model_id alone, and its nested form both
#[derive(Deserialize)]
struct ModelPath {
    model_id: Option<String>,
    rest: Option<String>,
}

// which of the two dispatch methods a path selects
#[derive(Clone, Copy)]
enum Pipeline {
    Generate,
    Stream,
}

// the six POST routes: both prefixes reach one handler, and a wrong method on a known suffix is Starlette's 405
pub fn routes<K>(state: GenaiRoutesState<K>) -> Router
where
    K: Clone + Send + Sync + 'static,
{
    // any() adds the fallback for every other method and skips axum's own Allow header, so the 404 stays bare
    let models = post(handle::<K>).merge(any(method_not_allowed));
    Router::new()
        .route(V1BETA_MODELS, models.clone())
        .route(MODEL_INFO_PATH, models.clone())
        .route(MODELS_NESTED, models)
        // axum's extractor default of 2 MB would answer before B1100, which owns the JSON limit and its facts
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}

// B003's key auth inserts the caller's key; a request without one never reaches the pipeline
async fn handle<K>(
    State(state): State<GenaiRoutesState<K>>,
    Extension(key): Extension<K>,
    Path(path): Path<ModelPath>,
    request: Parts,
    body: Bytes,
) -> Response
where
    K: Clone + Send + Sync + 'static,
{
    let name = model_name(&path);
    let Some((model, operation)) = operation::split(&name) else {
        return unmatched(&path);
    };
    let mut data = match request::decode(&body) {
        Ok(data) => data,
        Err(error) => return error::request_body_failure(&error),
    };
    match operation {
        Operation::GenerateContent => {
            request::with_model(&mut data, model);
            let call = GenerateContentCall {
                model,
                data: &data,
                key: &key,
                request: &request,
            };
            dispatch(&state, call, Pipeline::Generate).await
        }
        Operation::StreamGenerateContent => {
            request::with_model(&mut data, model);
            request::with_stream_flags(&mut data);
            let call = GenerateContentCall {
                model,
                data: &data,
                key: &key,
                request: &request,
            };
            dispatch(&state, call, Pipeline::Stream).await
        }
        Operation::CountTokens => count_tokens(&state, model, &data).await,
    }
}

// a lone segment always meets the model info route first, so only the other templates check the suffix
async fn method_not_allowed(Path(path): Path<ModelPath>) -> Response {
    if path.rest.is_some() && operation::split(&model_name(&path)).is_some() {
        response::method_not_allowed("POST")
    } else {
        unmatched(&path)
    }
}

// FastAPI's {model_name:path} as one string: the nested template splits the name at its first slash
fn model_name(path: &ModelPath) -> String {
    match (&path.model_id, &path.rest) {
        (Some(head), Some(tail)) => format!("{head}/{tail}"),
        (Some(name), None) | (None, Some(name)) => name.clone(),
        (None, None) => String::new(),
    }
}

// LiteLLM includes GET /models/{model_id} before the Google router, so Starlette's first partial match on a lone segment is that route and its 405
fn unmatched(path: &ModelPath) -> Response {
    if path.rest.is_none() {
        response::method_not_allowed("GET")
    } else {
        response::not_found()
    }
}

async fn dispatch<K>(
    state: &GenaiRoutesState<K>,
    call: GenerateContentCall<'_, K>,
    pipeline: Pipeline,
) -> Response
where
    K: Sync,
{
    let outcome = match pipeline {
        Pipeline::Generate => state.generation.generate(call).await,
        Pipeline::Stream => state.generation.stream(call).await,
    };
    match outcome {
        Ok(answer) => response::generation(answer),
        Err(LlmApiAnswer::Proxy(exception)) => {
            error::failure_response(&exception, state.include_call_id_in_error_body)
        }
        Err(LlmApiAnswer::Status(answer)) => answer.into_response(),
    }
}

async fn count_tokens<K>(state: &GenaiRoutesState<K>, model: &str, data: &Object) -> Response {
    let contents = match request::contents(data) {
        Ok(contents) => contents,
        Err(exception) => {
            return error::failure_response(&exception, state.include_call_id_in_error_body);
        }
    };
    let messages = match state.translator.messages(model, &contents) {
        Ok(messages) => messages,
        Err(exception) => {
            return error::failure_response(&exception, state.include_call_id_in_error_body);
        }
    };
    let request = TokenCountRequest {
        model: model.to_owned(),
        contents,
        messages,
    };
    match state.token_counter.count_tokens(&request, true).await {
        Ok(counted) => response::token_count(counted),
        Err(exception) => error::failure_response(&exception, state.include_call_id_in_error_body),
    }
}
