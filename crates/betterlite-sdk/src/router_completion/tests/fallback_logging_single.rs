use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;

use super::logging_handle::handle_counts;
use super::support::{Harness, deployment, lock, settings, text};
use crate::call_setup::RequestMap;
use crate::rag_query_call::pipeline::tests::logging_handle;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::types::{
    AttemptScope, Deployment, FallbackRun, RouterError, SyncAnswer, SyncAttempt,
};
use crate::router_single_calls::ports::{BlockingFallbacks, PreCallChecks};
use crate::router_single_calls::{AsyncCall, RouterSingleCalls};

struct Unused;

#[async_trait]
impl BlockingFallbacks for Unused {
    fn num_retries(&self) -> i64 {
        panic!("an async embedding uses the async walk")
    }

    async fn run(
        &self,
        _run: Box<FallbackRun>,
        _attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        Err(RouterError::from("an async embedding uses the async walk"))
    }
}

impl PreCallChecks for Unused {
    fn check(&self, _deployment: &Deployment, _request: &RequestMap) -> Result<(), RouterError> {
        Err(RouterError::from(
            "the fallback port answers before the deployment pick",
        ))
    }
}

#[async_trait]
impl GenericCallExecutor for Unused {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        Err(GenericError::UnknownCallType(request.call_type))
    }
}

#[tokio::test]
async fn fallback_logging_embedding_uses_the_same_scope() {
    let harness = Harness::new(settings(), deployment("embed", "embedding-model"));
    *lock(&harness.fallbacks.async_reply) = Some(Json::Null);
    let handle = logging_handle();
    let scope = AttemptScope {
        logging: Some(handle.clone()),
        caller: None,
    };
    let calls = RouterSingleCalls::new(
        harness.router,
        Arc::new(Unused),
        Arc::new(Unused),
        vec![("aembedding".to_owned(), Arc::new(Unused))],
    )
    .unwrap();
    let call = AsyncCall::Embedding(text("input"));
    calls
        .async_call("embed", call, RequestMap::new(), &scope)
        .await
        .unwrap();
    assert_eq!(
        handle_counts(&lock(&harness.fallbacks.handles), &handle),
        (1, 0)
    );
}
