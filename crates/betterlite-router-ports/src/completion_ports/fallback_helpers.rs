use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::chains::FallbackTarget;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::fallback_attempts::engine::attempts::run_async_fallback;
use betterlite_router::fallback_attempts::engine::{ChainHop, FailedHop, FallbackSuccessors, Walk};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::{HopRequest, HopSource};
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_plans::chains::resolve_for_lookup_groups;
use betterlite_router::fallback_plans::groups::{
    fallback_lookup_groups, fallbacks_disabled_for_request,
};
use betterlite_router::retry_policy::eligibility::Availability;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::headers::Response;
use betterlite_router::routing_retries::attempt::{
    AttemptDispatch, AttemptFailure, AttemptRequest, ProviderFailure,
};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, SyncAnswer, SyncAttempt,
};
use rand::Rng;

use super::errors::RETRY_SKIPPED;
use super::fallback_support::provider_failure;

#[derive(Clone)]
pub(super) enum AttemptKind {
    Async(Arc<dyn AsyncAttempt>),
    Sync(Arc<dyn SyncAttempt>),
}

pub(super) enum Answer {
    Async(AsyncAnswer),
    Sync(SyncAnswer),
}

pub(super) struct Source {
    kind: AttemptKind,
    snapshot: Arc<DeploymentCatalog>,
    stash: Mutex<Option<Answer>>,
}

impl Source {
    pub(super) const fn new(kind: AttemptKind, snapshot: Arc<DeploymentCatalog>) -> Self {
        Self {
            kind,
            snapshot,
            stash: Mutex::new(None),
        }
    }

    pub(super) fn stash(&self) -> &Mutex<Option<Answer>> {
        &self.stash
    }
}

pub(super) struct Dispatch<'hop> {
    kind: &'hop AttemptKind,
    hop: &'hop HopRequest,
    snapshot: &'hop DeploymentCatalog,
    stash: &'hop Mutex<Option<Answer>>,
}

impl HopSource for Source {
    type Dispatch<'hop> = Dispatch<'hop>;

    fn dispatch<'hop>(&'hop mut self, hop: &'hop HopRequest) -> Self::Dispatch<'hop> {
        Dispatch {
            kind: &self.kind,
            hop,
            snapshot: self.snapshot.as_ref(),
            stash: &self.stash,
        }
    }

    fn model_group_size(&self, model_group: &str) -> usize {
        self.snapshot
            .name_index
            .get(model_group)
            .map_or(0, Vec::len)
    }
}

impl Dispatch<'_> {
    fn finish(&self, answer: Answer) -> Result<Response, AttemptFailure> {
        let fields = match &answer {
            Answer::Async(AsyncAnswer::Response(body)) => object_fields(body),
            Answer::Async(AsyncAnswer::Stream(_)) => None,
            Answer::Sync(SyncAnswer::Response(body)) => object_fields(body),
            Answer::Sync(SyncAnswer::Stream(_)) => None,
        };
        if let Some(fields) = fields {
            return Ok(Response::Object(fields));
        }
        let streaming = matches!(
            &answer,
            Answer::Async(AsyncAnswer::Stream(_)) | Answer::Sync(SyncAnswer::Stream(_))
        );
        let mut held = self.stash.lock().unwrap_or_else(PoisonError::into_inner);
        *held = Some(answer);
        if streaming {
            Ok(Response::Stream)
        } else {
            Ok(Response::Opaque)
        }
    }
}

#[async_trait]
impl AttemptDispatch for Dispatch<'_> {
    type Response = Response;

    async fn attempt<R>(
        &mut self,
        request: AttemptRequest<'_>,
        _random: &mut R,
    ) -> Result<Response, AttemptFailure>
    where
        R: Rng + Send,
    {
        let mut attempts = self.hop.request.clone();
        if request.skipped_deployment_ids.is_empty() {
            attempts.shift_remove(RETRY_SKIPPED);
        } else {
            let skipped = request
                .skipped_deployment_ids
                .iter()
                .cloned()
                .map(Json::Text)
                .collect();
            attempts.insert(RETRY_SKIPPED.to_owned(), Json::List(skipped));
        }
        match self.kind {
            AttemptKind::Async(attempt) => match attempt.call(attempts).await {
                Ok(answer) => self.finish(Answer::Async(answer)),
                Err(error) => Err(AttemptFailure::Provider(Box::new(provider_failure(error)))),
            },
            AttemptKind::Sync(attempt) => match attempt.call(attempts).await {
                Ok(answer) => self.finish(Answer::Sync(answer)),
                Err(error) => Err(AttemptFailure::Provider(Box::new(provider_failure(error)))),
            },
        }
    }

    async fn availability(&mut self) -> Result<Availability, RoutingError> {
        let count = self
            .snapshot
            .name_index
            .get(&self.hop.model_group)
            .map_or(0, Vec::len);
        Ok(Availability {
            healthy_deployments: count,
            all_deployments: count,
            context_window_fallbacks: None,
            content_policy_fallbacks: None,
            regular_fallbacks: None,
        })
    }

    fn mock_rate_limit(&mut self, _model_group: &str) -> Result<(), ErrorClass> {
        Ok(())
    }
}

fn object_fields(body: &Json) -> Option<JsonObject> {
    if let Json::Object(fields) = body {
        Some(fields.clone())
    } else {
        None
    }
}

pub(super) struct Successors;

#[async_trait]
impl FallbackSuccessors for Successors {
    async fn fallback_after_failure<S, R>(
        &mut self,
        source: &mut S,
        walk: &mut Walk<'_, '_>,
        failed: FailedHop<'_>,
        random: &mut R,
    ) -> Result<Response, FallbackError>
    where
        S: HopSource + Send,
        R: Rng + Send,
    {
        let class = failed.error.class();
        let disabled = {
            let state = request_metadata(failed.request);
            fallbacks_disabled_for_request(&state, false)
        };
        if disabled {
            return Err(failed.error);
        }
        let settings = walk.run.settings;
        let chain = if matches!(class, ErrorClass::ContextWindowExceeded(_)) {
            &settings.context_window_fallbacks
        } else if matches!(class, ErrorClass::ContentPolicyViolation(_)) {
            &settings.content_policy_fallbacks
        } else {
            &settings.fallbacks
        };
        let found = {
            let state = request_metadata(failed.request);
            let lookup = fallback_lookup_groups(&state, failed.group.as_deref());
            resolve_for_lookup_groups(chain, &lookup, walk.run.names)
        };
        let Some(found) = found else {
            return Err(failed.error);
        };
        // the successor borrows the walk mutably, so the chain it resolved is owned first
        let chain: Vec<FallbackTarget> = found.targets.into_iter().cloned().collect();
        let targets: Vec<&FallbackTarget> = chain.iter().collect();
        let hop = ChainHop {
            failed,
            chain: &targets,
        };
        run_async_fallback(source, self, hop, walk, random).await
    }
}
