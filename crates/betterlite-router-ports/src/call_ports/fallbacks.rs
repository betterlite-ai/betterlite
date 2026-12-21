use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::fallback_attempts::targets::update_kwargs_before_fallbacks;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::ports::FallbackRuns as _;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError, RouterStream, SyncAnswer, SyncAttempt,
};
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks};
use betterlite_sdk::router_single_calls::ports::BlockingFallbacks;

use super::errors::{fallback_error, generic_from_router, retry_skip_id, router_from_generic};
use crate::completion_ports::fallbacks::{FallbacksAdapter, FallbacksConfig};
use crate::router_source::RouterSource;

const RETRY_POP_KEYS: [&str; 6] = [
    "original_function",
    "fallbacks",
    "context_window_fallbacks",
    "content_policy_fallbacks",
    "model_group_retry_policy",
    "num_retries",
];

pub struct GenericFallbacksAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<FallbacksConfig>,
}

struct MarkerStream;

#[async_trait]
impl RouterStream for MarkerStream {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        Ok(None)
    }

    async fn close(&mut self) {}

    fn hidden_params(&self) -> JsonObject {
        JsonObject::new()
    }
}

struct BridgeAttempt {
    attempt: Arc<dyn GenericAttempt>,
    slot: Arc<Mutex<Option<GenericOutcome>>>,
}

impl BridgeAttempt {
    fn stash(&self, outcome: GenericOutcome) {
        let mut held = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        *held = Some(outcome);
    }
}

#[async_trait]
impl AsyncAttempt for BridgeAttempt {
    async fn call(&self, mut request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        for key in RETRY_POP_KEYS {
            request.shift_remove(key);
        }
        let outcome = self
            .attempt
            .call(request)
            .await
            .map_err(router_from_generic)?;
        match outcome {
            GenericOutcome::Json(Json::Object(fields)) => {
                Ok(AsyncAnswer::Response(Box::new(Json::Object(fields))))
            }
            GenericOutcome::Json(value) => {
                self.stash(GenericOutcome::Json(value));
                Ok(AsyncAnswer::Response(Box::new(Json::Text(String::new()))))
            }
            GenericOutcome::Bytes(bytes) => {
                self.stash(GenericOutcome::Bytes(bytes));
                Ok(AsyncAnswer::Response(Box::new(Json::Text(String::new()))))
            }
            GenericOutcome::Http(reply) => {
                self.stash(GenericOutcome::Http(reply));
                Ok(AsyncAnswer::Response(Box::new(Json::Text(String::new()))))
            }
            GenericOutcome::Stream(stream) => {
                self.stash(GenericOutcome::Stream(stream));
                Ok(AsyncAnswer::Stream(Box::new(MarkerStream)))
            }
        }
    }
}

impl GenericFallbacks for GenericFallbacksAdapter {
    fn update(
        &self,
        model: &str,
        request: &mut RequestMap,
        metadata_key: &str,
    ) -> Result<(), RouterError> {
        let router = self.source.current()?;
        update_kwargs_before_fallbacks(request, model, &router.aliases, metadata_key)
            .map_err(fallback_error)
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError> {
        let _router = self
            .source
            .current()
            .map_err(|error| GenericError::from(RouterError::from(error).class))?;
        let retry_skip = retry_skip_id(&run.request);
        let slot = Arc::new(Mutex::new(None));
        let bridge = BridgeAttempt {
            attempt,
            slot: Arc::clone(&slot),
        };
        let adapter = FallbacksAdapter {
            source: Arc::clone(&self.source),
            config: Arc::clone(&self.config),
        };
        let answer = adapter
            .run(run, Arc::new(bridge))
            .await
            .map_err(|error| generic_from_router(error, retry_skip))?;
        let stashed = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
        match answer {
            AsyncAnswer::Response(body) => match stashed {
                Some(outcome) => Ok(outcome),
                None => Ok(GenericOutcome::Json(*body)),
            },
            AsyncAnswer::Stream(marker) => {
                drop(marker);
                match stashed {
                    Some(outcome) => Ok(outcome),
                    None => Err(generic_from_router(
                        RouterError::from("the fallback walk returned no stream"),
                        retry_skip,
                    )),
                }
            }
        }
    }
}

pub struct BlockingFallbacksAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<FallbacksConfig>,
}

#[async_trait]
impl BlockingFallbacks for BlockingFallbacksAdapter {
    fn num_retries(&self) -> i64 {
        self.config.num_retries
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        let _router = self.source.current()?;
        FallbacksAdapter {
            source: Arc::clone(&self.source),
            config: Arc::clone(&self.config),
        }
        .run_sync(run, attempt)
        .await
    }
}
