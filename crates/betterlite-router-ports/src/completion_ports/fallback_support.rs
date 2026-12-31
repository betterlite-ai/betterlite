use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_plans::chains::ProviderNames;
use betterlite_router::router_core::headers::{Response, ensure_additional_headers_dict};
use betterlite_router::routing_retries::attempt::ProviderFailure;
use betterlite_router::routing_timeouts::error::TimeoutError;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, RouterError, RouterStream, SyncAnswer,
};

use super::error_classes::{context, routing_error, timeout_error};
use super::fallback_helpers::{Answer, AttemptKind};
use super::retry_after::retry_after_seconds;

const ADDITIONAL_HEADERS: &str = "additional_headers";

pub(super) struct NameTables {
    catalog: Arc<ModelCatalog>,
    known: BTreeSet<String>,
    custom: BTreeSet<String>,
    environment: BTreeMap<String, String>,
    registry: JSONProviderRegistry,
}

impl NameTables {
    pub(super) fn new(snapshot: &DeploymentCatalog) -> Self {
        let mut bundled = BundledCatalog::default();
        Self {
            catalog: bundled.get(),
            known: snapshot.name_index.keys().cloned().collect(),
            custom: BTreeSet::new(),
            environment: BTreeMap::new(),
            registry: JSONProviderRegistry::load(),
        }
    }

    pub(super) fn names(&self) -> ProviderNames<'_> {
        ProviderNames {
            catalog: self.catalog.as_ref(),
            known_model_names: &self.known,
            custom_providers: &self.custom,
            environment: &self.environment,
            registry: &self.registry,
        }
    }
}

pub(super) fn provider_failure(error: RouterError) -> ProviderFailure {
    let retry_after = retry_after_seconds(error.response_headers.as_deref(), SystemTime::now());
    ProviderFailure {
        error: error.class,
        deployment_id: error.failed_deployment_id,
        deployment_num_retries: error
            .num_retries
            .and_then(|count| u32::try_from(count).ok()),
        retry_after,
    }
}

pub(super) fn routing_timeout(source: TimeoutError) -> RouterError {
    let mut error = timeout_error(source.to_string(), source.status_code(), None, "");
    error.routing_timeout = Some(Box::new(source));
    error
}

pub(crate) fn fallback_error(error: FallbackError) -> RouterError {
    match error {
        FallbackError::Provider(failure) => {
            let mut router = RouterError::from(failure.error);
            router.failed_deployment_id = failure.deployment_id;
            router
        }
        FallbackError::Routing(routing) => routing_error(*routing),
        FallbackError::Timeout(timeout) => routing_timeout(timeout),
        FallbackError::Backoff { seconds, source } => RouterError::from(format!(
            "the retry backoff of {seconds} seconds failed: {source}"
        )),
        FallbackError::InvalidField { field, expected } => {
            let message = format!("the request field {field} must be {expected}");
            RouterError::from(ErrorClass::BadRequest(Box::new(
                ResponseDetails::<400>::from(context(message, None, Some(""))),
            )))
        }
        FallbackError::Unsupported { feature } => RouterError::from(format!(
            "the {feature} fallback successor is not executed by the fallback engine"
        )),
    }
}

pub(super) fn answer_from_response(
    response: Response,
    kind: &AttemptKind,
    stash: &Mutex<Option<Answer>>,
) -> Result<Answer, RouterError> {
    if let Response::Object(fields) = response {
        let body = Box::new(Json::Object(fields));
        return Ok(match kind {
            AttemptKind::Async(_) => Answer::Async(AsyncAnswer::Response(body)),
            AttemptKind::Sync(_) => Answer::Sync(SyncAnswer::Response(body)),
        });
    }
    let mut held = stash.lock().unwrap_or_else(PoisonError::into_inner);
    let answer = held
        .take()
        .ok_or_else(|| RouterError::from("the fallback walk returned no answer"))?;
    if let Response::Attributed(hidden) = response
        && let Answer::Async(AsyncAnswer::Stream(inner)) = answer
    {
        let routed = Routed(inner, hidden);
        return Ok(Answer::Async(AsyncAnswer::Stream(Box::new(routed))));
    }
    Ok(answer)
}

struct Routed(Box<dyn RouterStream>, RequestMap);

#[async_trait]
impl RouterStream for Routed {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        self.0.next_chunk().await
    }

    async fn close(&mut self) {
        self.0.close().await;
    }

    // The walk's stamp under the stream's live identity: a mid-stream fallback the stream adopted since then names its own deployment
    fn hidden_params(&self) -> RequestMap {
        let live = self.0.hidden_params();
        let mut headers = ensure_additional_headers_dict(&self.1);
        headers.extend(ensure_additional_headers_dict(&live));
        let mut hidden = self.1.clone();
        hidden.extend(live);
        hidden.insert(ADDITIONAL_HEADERS.to_owned(), Json::Object(headers));
        hidden
    }
}

pub(super) fn into_async(answer: Answer) -> Result<AsyncAnswer, RouterError> {
    if let Answer::Async(result) = answer {
        return Ok(result);
    }
    Err(RouterError::from(
        "the asynchronous fallback walk returned a synchronous answer",
    ))
}

pub(super) fn into_sync(answer: Answer) -> Result<SyncAnswer, RouterError> {
    match answer {
        Answer::Sync(result) => Ok(result),
        Answer::Async(_) => Err(RouterError::from(
            "the synchronous fallback walk returned an asynchronous answer",
        )),
    }
}
