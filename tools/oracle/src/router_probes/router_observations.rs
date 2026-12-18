use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;

use betterlite_core::api::responses_usage::{Usage, UsageInput, normalize_usage};
use betterlite_router::cooldown_decisions::failure::Seconds;
use betterlite_router::cooldown_policy::service::{CooldownAttempt, CooldownSource};
use betterlite_router::retry_policy::retry_after::parse_retry_after;
use betterlite_router::router_observations::RouterObservations;
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_router::router_observations::failure::{self, AsyncFailureEvent};
use betterlite_router::router_observations::keys::{outcome_keys, usage_keys};
use betterlite_router::router_observations::success::{
    self, ObservationMetadata, RequestFacts, ResponseEvent, SuccessEvent,
};
use betterlite_router::router_observations::usage::DeploymentUsage;
use betterlite_router::routing_read_batch::{RequestReads, RoutingReadBatch};

use crate::router_probes::ProbeOutput;
use crate::router_probes::cooldown_policy::fixtures::{ProbeFixture, clock_at};
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

mod input;

use self::input::{
    FailureInput, Payload, Step, deployment_descriptions, deployment_usage, failure_facts,
    group_id, router_spec,
};

// the enum in mod.rs would otherwise carry every field of this payload inline in its largest variant
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Input(Box<Payload>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    pub steps: Vec<StepOutput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepOutput {
    pub key: Option<String>,
    pub cooldown: Option<bool>,
    pub successes: i64,
    pub failures: i64,
    pub tpm: Option<i64>,
    pub rpm: Option<i64>,
    // the cooldown cache's own float, written the way the Python probe formats it
    pub cooldown_time: Option<String>,
}

struct Scenario<'payload> {
    payload: &'payload Payload,
    fixture: ProbeFixture,
    request: RequestFacts<'payload>,
    usage: DeploymentUsage,
    now: DateTime<Utc>,
}

impl<'payload> Scenario<'payload> {
    fn new(payload: &'payload Payload) -> Result<Self, OperationError> {
        let now = DateTime::from_timestamp_millis(payload.now_millis)
            .ok_or_else(|| invalid("the probe clock is out of range"))?;
        let clock = clock_at(payload.now_millis).map_err(|message| invalid(&message))?;
        let router = router_spec(payload);
        let deployments = deployment_descriptions(payload);
        let fixture = ProbeFixture::build(&router, &deployments, &clock)
            .map_err(|message| invalid(&message))?;
        Ok(Self {
            payload,
            fixture,
            request: RequestFacts {
                model_group: Some(&payload.catalog.model_group),
                deployment_name: &payload.catalog.model,
                deployment_id: Some(&payload.catalog.target_id),
            },
            usage: deployment_usage(&payload.catalog.limits),
            now,
        })
    }

    fn observations(&self) -> RouterObservations<'_> {
        RouterObservations {
            counters: self.fixture.counters.as_ref(),
        }
    }

    async fn run_step(
        &self,
        metadata: &mut ObservationMetadata,
        step: &Step,
    ) -> Result<(Option<String>, Option<bool>), OperationError> {
        match step {
            Step::Success {
                call_type,
                standard_logging_object,
                total_tokens,
            } => {
                let total = standard_logging_object.then_some(*total_tokens);
                Ok((self.success(call_type.as_deref(), total, metadata), None))
            }
            Step::Response { total_tokens } => {
                self.response(*total_tokens, metadata)?;
                Ok((None, None))
            }
            Step::Failure { failure } => Ok((None, Some(self.failure(failure).await?))),
            Step::AsyncFailure { call_type } => {
                self.async_failure(call_type.as_deref())?;
                Ok((None, None))
            }
        }
    }

    fn success(
        &self,
        call_type: Option<&str>,
        total_tokens: Option<i64>,
        metadata: &ObservationMetadata,
    ) -> Option<String> {
        let event = SuccessEvent {
            call_type,
            total_tokens,
            request: self.request,
            deployment: Some(&self.usage),
        };
        success::on_success(&self.observations(), &event, metadata, self.now)
    }

    fn response(
        &self,
        total_tokens: i64,
        metadata: &mut ObservationMetadata,
    ) -> Result<(), OperationError> {
        let usage = usage_with(total_tokens)?;
        let event = ResponseEvent {
            usage: &usage,
            request: self.request,
            deployment: Some(&self.usage),
        };
        // LiteLLM's increment_deployment_usage_for_response reports nothing back to its caller
        let _counted =
            success::count_response_usage(&self.observations(), &event, metadata, self.now);
        Ok(())
    }

    async fn failure(&self, failure: &FailureInput) -> Result<bool, OperationError> {
        let facts = failure_facts(failure)?;
        let header_retry_after = failure
            .retry_after
            .as_deref()
            .and_then(|value| parse_retry_after(value.as_bytes()).ok())
            .map(|retry_after| retry_after.seconds_until(self.payload.now_millis))
            .filter(|seconds| *seconds >= 0)
            .and_then(|seconds| Decimal::from(seconds).to_f64())
            .map(Seconds);
        let attempt = CooldownAttempt {
            deployment_id: &self.payload.catalog.target_id,
            failure: &facts,
            exception: "probe failure",
            header_retry_after,
            requested_model_group: Some(&self.payload.catalog.model_group),
        };
        self.fixture
            .cooling(CooldownSource::Callback(&attempt))
            .await
            .map_err(|error| invalid(&error.to_string()))
    }

    fn async_failure(&self, call_type: Option<&str>) -> Result<(), OperationError> {
        let event = AsyncFailureEvent {
            call_type,
            model_group: Some(&self.payload.catalog.model_group),
            deployment_name: &self.payload.catalog.model,
            deployment_id: Some(&self.payload.catalog.target_id),
        };
        failure::on_async_failure(&self.observations(), &event, self.now)
            .map_err(|error| invalid(&error.to_string()))
    }

    async fn active_cooldown_time(&self, target: &str) -> Result<Option<String>, OperationError> {
        let mut batch = RoutingReadBatch::default();
        let mut request = RequestReads::default();
        let model_ids = [target.to_owned()];
        let active = self
            .fixture
            .service
            .cooldown_debug_info(&mut batch, &mut request, &model_ids)
            .await
            .map_err(|error| invalid(&error.to_string()))?;
        Ok(active
            .first()
            .map(|entry| format!("{:.6}", entry.record.cooldown_time)))
    }

    async fn observe(
        &self,
        key: Option<String>,
        cooldown: Option<bool>,
    ) -> Result<StepOutput, OperationError> {
        let target = self.payload.catalog.target_id.as_str();
        let outcome = outcome_keys(target);
        let (tpm, rpm) = self.group_usage();
        let cooldown_time = self.active_cooldown_time(target).await?;
        Ok(StepOutput {
            key,
            cooldown,
            successes: self
                .fixture
                .counters
                .read(&outcome.successes)
                .unwrap_or_default(),
            failures: self
                .fixture
                .counters
                .read(&outcome.failures)
                .unwrap_or_default(),
            tpm,
            rpm,
            cooldown_time,
        })
    }

    // Router.get_model_group_usage: the int counters of every deployment in the group, summed per limit
    fn group_usage(&self) -> (Option<i64>, Option<i64>) {
        let mut tpm: Option<i64> = None;
        let mut rpm: Option<i64> = None;
        for index in 0..self.payload.catalog.group_size {
            let id = group_id(&self.payload.catalog.target_id, index);
            let keys = usage_keys(&id, &self.payload.catalog.model, self.now);
            if let Some(value) = self.fixture.counters.read(&keys.tpm) {
                tpm = Some(tpm.unwrap_or_default().saturating_add(value));
            }
            if let Some(value) = self.fixture.counters.read(&keys.rpm) {
                rpm = Some(rpm.unwrap_or_default().saturating_add(value));
            }
        }
        (tpm, rpm)
    }
}

fn invalid(message: &str) -> OperationError {
    OperationError::InvalidRequest {
        message: message.to_owned(),
    }
}

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| OperationError::InvalidRequest {
            message: format!("the scenario runtime could not start: {source}"),
        })?;
    let output = runtime.block_on(scenario(&input.0))?;
    Ok(ProbeOutput::RouterObservations(output))
}

async fn scenario(payload: &Payload) -> Result<Output, OperationError> {
    let scenario = Scenario::new(payload)?;
    let mut metadata = ObservationMetadata::default();
    let mut steps = Vec::with_capacity(payload.steps.len());
    for step in &payload.steps {
        let (key, cooldown) = scenario.run_step(&mut metadata, step).await?;
        steps.push(scenario.observe(key, cooldown).await?);
    }
    Ok(Output { steps })
}

fn usage_with(total_tokens: i64) -> Result<Usage, OperationError> {
    let mut usage =
        normalize_usage(UsageInput::Absent).map_err(|error| invalid(&error.to_string()))?;
    usage.total_tokens = total_tokens;
    Ok(usage)
}
