use std::future::Future;
use std::sync::{Arc, Weak};

use betterlite_models::decisions::Json;
use betterlite_router::semantic_router::service::{CallerContext, RouteEmbedder};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{AttemptScope, SyncAnswer};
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

    async fn embed_documents(
        &self,
        model: &str,
        texts: Vec<String>,
    ) -> Result<Vec<Vec<f64>>, Self::Error> {
        route_embed(&self.calls()?.single, model, Embed::Documents(texts)).await
    }

    fn embed_query(
        &self,
        model: &str,
        text: String,
        raw_text: &str,
        caller: &CallerContext,
    ) -> impl Future<Output = Result<Vec<Vec<f64>>, Self::Error>> + Send {
        let call = Embed::Query {
            text,
            request: Box::new(query_request(model, raw_text, caller)),
        };
        async move { route_embed(&self.calls()?.single, model, call).await }
    }
}

// the encoder's two router calls; the query's kwargs are boxed so both variants stay one size
pub enum Embed {
    // SemanticRouter builds its route index through the encoder's blocking __call__, so Router.embedding runs
    Documents(Vec<String>),
    // AutoRouter's aencode_queries: Router.aembedding over the one query text, with the caller's fields beside it
    Query {
        text: String,
        request: Box<RequestMap>,
    },
}

pub async fn route_embed(
    single: &RouterSingleCalls,
    model: &str,
    call: Embed,
) -> Result<Vec<Vector>, EmbedError> {
    let answer = match call {
        Embed::Documents(texts) => {
            let input = Json::List(texts.into_iter().map(Json::Text).collect());
            let answered = single
                .blocking_call(model, BlockingCall::Embedding(input), RequestMap::new())
                .await;
            answered.map(|sync| match sync {
                SyncAnswer::Response(body) => Some(body),
                SyncAnswer::Stream(_) => None,
            })
        }
        Embed::Query { text, request } => {
            let input = Json::List(vec![Json::Text(text)]);
            let answered = single
                .async_call(
                    model,
                    AsyncCall::Embedding(input),
                    *request,
                    &AttemptScope::default(),
                )
                .await;
            answered.map(async_body)
        }
    };
    answer_vectors(answer)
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
