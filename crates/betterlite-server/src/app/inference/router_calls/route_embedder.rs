use std::future::Future;
use std::sync::{Arc, Weak};

use betterlite_models::decisions::Json;
use betterlite_router::semantic_router::service::{CallerContext, RouteEmbedder};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::SyncAnswer;
use betterlite_sdk::router_single_calls::{AsyncCall, BlockingCall, RouterSingleCalls};
use betterlite_semantic::{EmbedError, Vector};

use super::embedder::{answer_vectors, async_body};
use super::{RouterCalls, router_calls};
use crate::routing::semantic_router::proxy_server_request;
use crate::state::ServerState;

mod tests;

// LiteLLMRouterEncoder over the proxy router; the state is weak so the registration in Shared holds no cycle
pub struct RouterRouteEmbedder {
    pub state: Weak<ServerState>,
}

impl RouterRouteEmbedder {
    // the encoder reads litellm_router_instance on every call, so the calls are built per call from the live state
    fn calls(&self) -> Result<RouterCalls, EmbedError> {
        let state: Arc<ServerState> = self
            .state
            .upgrade()
            .ok_or_else(|| EmbedError::Other(String::from("the server state is gone")))?;
        router_calls(&state).map_err(|error| EmbedError::Other(error.to_string()))
    }
}

impl RouteEmbedder for RouterRouteEmbedder {
    type Error = EmbedError;

    fn embed_documents(
        &self,
        model: &str,
        texts: Vec<String>,
    ) -> impl Future<Output = Result<Vec<Vec<f64>>, Self::Error>> + Send {
        let calls = self.calls();
        let model = model.to_owned();
        async move {
            match calls {
                Ok(built) => route_documents(&built.single, &model, texts).await,
                Err(error) => Err(error),
            }
        }
    }

    fn embed_query(
        &self,
        model: &str,
        text: String,
        raw_text: &str,
        caller: &CallerContext,
    ) -> impl Future<Output = Result<Vec<Vec<f64>>, Self::Error>> + Send {
        let calls = self.calls();
        let request = query_request(model, raw_text, caller);
        let model = model.to_owned();
        async move {
            match calls {
                Ok(built) => route_query(&built.single, &model, text, request).await,
                Err(error) => Err(error),
            }
        }
    }
}

// SemanticRouter builds its route index through the encoder's blocking __call__, so Router.embedding runs
pub async fn route_documents(
    single: &RouterSingleCalls,
    model: &str,
    texts: Vec<String>,
) -> Result<Vec<Vector>, EmbedError> {
    let input = Json::List(texts.into_iter().map(Json::Text).collect());
    let answer = single
        .blocking_call(model, BlockingCall::Embedding(input), RequestMap::new())
        .await;
    answer_vectors(answer.map(|answered| match answered {
        SyncAnswer::Response(body) => Some(body),
        SyncAnswer::Stream(_) => None,
    }))
}

// AutoRouter's aencode_queries: Router.aembedding over the one query text, with the caller's fields beside it
pub async fn route_query(
    single: &RouterSingleCalls,
    model: &str,
    text: String,
    request: RequestMap,
) -> Result<Vec<Vector>, EmbedError> {
    let input = Json::List(vec![Json::Text(text)]);
    let answer = single
        .async_call(model, AsyncCall::Embedding(input), request)
        .await;
    answer_vectors(answer.map(async_body))
}

// the keyword arguments _matched_route_name passes: the forwarded metadata, the whole text's body, the flag and the session ids
#[must_use]
pub fn query_request(model: &str, raw_text: &str, caller: &CallerContext) -> RequestMap {
    let mut request = RequestMap::new();
    request.insert(
        String::from("metadata"),
        Json::Object(caller.metadata.clone()),
    );
    request.insert(
        String::from("litellm_metadata"),
        Json::Object(caller.litellm_metadata.clone()),
    );
    request.insert(
        String::from("proxy_server_request"),
        proxy_server_request(model, raw_text),
    );
    request.insert(
        String::from("turn_off_message_logging"),
        caller
            .turn_off_message_logging
            .map_or(Json::Null, Json::Bool),
    );
    let sessions = [
        ("litellm_session_id", &caller.litellm_session_id),
        ("litellm_trace_id", &caller.litellm_trace_id),
    ];
    for (key, value) in sessions {
        if let Some(id) = value {
            request.insert(String::from(key), Json::Text(id.clone()));
        }
    }
    request
}
