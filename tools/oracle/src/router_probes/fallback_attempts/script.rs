use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::fallback_attempts::hops::{
    FallbackAccessCheck, FallbackBudgetCheck, HopRequest, HopSource,
};
use betterlite_router::fallback_attempts::metadata;
use betterlite_router::retry_policy::eligibility::Availability;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::headers::Response;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_retries::attempt::{
    AttemptDispatch, AttemptFailure, AttemptRequest, ProviderFailure,
};
use rand::Rng;

use super::wire::{Call, Payload, Step};

// Router.fallback_access_check and fallback_budget_check, both recording what they were asked
pub(super) struct Checks {
    pub(super) denied: Vec<String>,
    pub(super) over: Vec<String>,
    pub(super) logs: Mutex<Logs>,
}

#[derive(Default)]
pub(super) struct Logs {
    access: Vec<String>,
    budget: Vec<String>,
}

enum Kind {
    Access,
    Budget,
}

impl Checks {
    pub(super) fn new(input: &Payload) -> Self {
        Self {
            denied: input.denied.clone(),
            over: input.over_budget.clone(),
            logs: Mutex::default(),
        }
    }

    fn record(&self, kind: &Kind, model_group: &str) -> bool {
        let skipped = match kind {
            Kind::Access => &self.denied,
            Kind::Budget => &self.over,
        };
        let allowed = !skipped.iter().any(|name| name == model_group);
        let mut logs = self.logs.lock().unwrap_or_else(PoisonError::into_inner);
        match kind {
            Kind::Access => logs.access.push(model_group.to_owned()),
            Kind::Budget => logs.budget.push(model_group.to_owned()),
        }
        allowed
    }

    pub(super) fn lists(self) -> (Vec<String>, Vec<String>) {
        let logs = self
            .logs
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        (logs.access, logs.budget)
    }
}

#[async_trait]
impl FallbackAccessCheck for Checks {
    async fn authorized(
        &self,
        model_group: &str,
        _request: &JsonMap,
        _caller: Option<&UserAPIKeyAuth>,
    ) -> bool {
        self.record(&Kind::Access, model_group)
    }
}

#[async_trait]
impl FallbackBudgetCheck for Checks {
    async fn within_budget(
        &self,
        model_group: &str,
        _request: &JsonMap,
        _caller: Option<&UserAPIKeyAuth>,
    ) -> bool {
        self.record(&Kind::Budget, model_group)
    }
}

// Router.async_function_with_retries, scripted by the case's steps
pub(super) struct Scripted {
    pub(super) steps: VecDeque<Step>,
    pub(super) calls: Vec<Call>,
    pub(super) record: Vec<String>,
    pub(super) metadata_key: &'static str,
}

pub(super) struct Dispatch<'script> {
    script: &'script mut Scripted,
    hop: &'script HopRequest,
}

impl HopSource for Scripted {
    type Dispatch<'hop> = Dispatch<'hop>;

    fn dispatch<'hop>(&'hop mut self, hop: &'hop HopRequest) -> Self::Dispatch<'hop> {
        Dispatch { script: self, hop }
    }

    fn model_group_size(&self, _model_group: &str) -> usize {
        1_usize
    }
}

#[async_trait]
impl AttemptDispatch for Dispatch<'_> {
    type Response = Response;

    async fn attempt<R>(
        &mut self,
        _request: AttemptRequest<'_>,
        _random: &mut R,
    ) -> Result<Response, AttemptFailure>
    where
        R: Rng + Send,
    {
        let recorded = call(self.hop, self.script.metadata_key, &self.script.record);
        self.script.calls.push(recorded);
        match self.script.steps.pop_front() {
            Some(Step::Ok) => Ok(Response::Object(JsonObject::new())),
            Some(Step::Fail) | None => Err(provider_failure()),
        }
    }

    async fn availability(&mut self) -> Result<Availability, RoutingError> {
        Ok(Availability {
            healthy_deployments: 1_usize,
            all_deployments: 1_usize,
            context_window_fallbacks: None,
            content_policy_fallbacks: None,
            regular_fallbacks: None,
        })
    }

    fn mock_rate_limit(&mut self, _model_group: &str) -> Result<(), ErrorClass> {
        Ok(())
    }
}

fn provider_failure() -> AttemptFailure {
    AttemptFailure::Provider(Box::new(ProviderFailure {
        error: ErrorClass::InternalServer(Box::new(ErrorContext {
            message: String::from("probe"),
            model: None,
            provider: None,
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        })),
        deployment_id: Some(String::from("probe")),
        deployment_num_retries: None,
        retry_after: None,
    }))
}

// the kwargs one provider call saw, as the case names them
fn call(hop: &HopRequest, metadata_key: &str, record: &[String]) -> Call {
    let state = metadata::request_metadata(&hop.request);
    let values = match metadata_key {
        "litellm_metadata" => &state.litellm_metadata.values,
        _ => &state.metadata.values,
    };
    Call {
        group: values.model_group.clone().unwrap_or_default(),
        depth: integer(&hop.request, "fallback_depth"),
        max_fallbacks: integer(&hop.request, "max_fallbacks"),
        original: values.original_model_group.clone(),
        attempted: bucket_integer(&hop.request, metadata_key),
        body: record
            .iter()
            .map(|key| {
                (
                    key.clone(),
                    hop.request.get(key).cloned().unwrap_or(Json::Null),
                )
            })
            .collect(),
    }
}

fn bucket_integer(request: &JsonMap, metadata_key: &str) -> Option<i64> {
    let Some(Json::Object(fields)) = request.get(metadata_key) else {
        return None;
    };
    integer(fields, metadata::ATTEMPTED_FALLBACKS_KEY)
}

fn integer(request: &JsonMap, key: &str) -> Option<i64> {
    match request.get(key) {
        Some(Json::Number(number)) => number.as_i64(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}
