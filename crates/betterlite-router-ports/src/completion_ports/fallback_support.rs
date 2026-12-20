use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_plans::chains::ProviderNames;
use betterlite_router::router_core::headers::Response;
use betterlite_router::routing_retries::attempt::ProviderFailure;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError, SyncAnswer};

use super::fallback_helpers::{Answer, AttemptKind};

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

pub(super) fn parse_chain(value: &Json) -> Vec<FallbackChainEntry> {
    if matches!(value, Json::Null) {
        return Vec::new();
    }
    let Ok(text) = serde_json::to_string(value) else {
        return Vec::new();
    };
    if let Ok(entries) = serde_json::from_str::<Vec<FallbackChainEntry>>(&text) {
        return entries;
    }
    serde_json::from_str::<FallbackChainEntry>(&text)
        .map(|entry| vec![entry])
        .unwrap_or_default()
}

pub(super) fn provider_failure(error: RouterError) -> ProviderFailure {
    ProviderFailure {
        error: error.class,
        deployment_id: error.failed_deployment_id,
        deployment_num_retries: error
            .num_retries
            .and_then(|count| u32::try_from(count).ok()),
        retry_after: None,
    }
}

pub(super) fn fallback_error(error: FallbackError) -> RouterError {
    match error {
        FallbackError::Provider(class) => RouterError::from(*class),
        FallbackError::Routing(routing) => RouterError::from(routing.to_string()),
        FallbackError::Timeout(timeout) => RouterError::from(timeout.to_string()),
        FallbackError::Backoff { seconds, source } => RouterError::from(format!(
            "the retry backoff of {seconds} seconds failed: {source}"
        )),
        FallbackError::InvalidField { field, expected } => {
            RouterError::from(format!("the request field {field} must be {expected}"))
        }
        FallbackError::Unsupported { feature } => RouterError::from(format!(
            "the {feature} fallback successor is not executed by the fallback engine"
        )),
    }
}

pub(super) fn answer_from_response(
    response: Response,
    kind: AttemptKind,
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
    held.take()
        .ok_or_else(|| RouterError::from("the fallback walk returned no answer"))
}

pub(super) fn into_async(answer: Answer) -> Result<AsyncAnswer, RouterError> {
    if let Answer::Async(answer) = answer {
        return Ok(answer);
    }
    Err(RouterError::from(
        "the asynchronous fallback walk returned a synchronous answer",
    ))
}

pub(super) fn into_sync(answer: Answer) -> Result<SyncAnswer, RouterError> {
    match answer {
        Answer::Sync(answer) => Ok(answer),
        Answer::Async(_) => Err(RouterError::from(
            "the synchronous fallback walk returned an asynchronous answer",
        )),
    }
}
