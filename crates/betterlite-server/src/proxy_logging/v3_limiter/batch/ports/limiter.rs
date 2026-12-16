use super::inputs::RouterCredentials;
use super::stash::batch_backend_from_v3;
use super::{LimiterPortError, principal_from_auth};
use crate::proxy_logging::v3_limiter::SharedModelGroups;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::batch_limit_descriptors;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_limit_counters::ports::BatchCounterLimiter;
use betterlite_core::api::batch_limit_counters::records::{
    BatchCounterCode, BatchCounterLimitType, BatchCounterResponse, BatchCounterStatus,
    BatchReservationWindow,
};
use betterlite_core::api::batch_limit_descriptors::BatchLimitDescriptors;
use betterlite_core::api::batch_limit_descriptors::answer::BatchLimitAnswer;
use betterlite_core::api::batch_limit_descriptors::descriptors::{
    BatchDescriptorIncrements, BatchDescriptorRateLimit, BatchLimitDescriptor,
};
use betterlite_core::api::batch_limit_descriptors::input::{
    BatchLimitCall, BatchLimitDescriptorsInput, BatchModelUsage,
};
use betterlite_core::api::batch_limit_descriptors::limiter::BatchLimiterSource;
use betterlite_core::api::request_destination::RequestData;
use betterlite_rate_limit::atomic_counter::payload::IncrementAmounts;
use betterlite_rate_limit::identity_descriptors::agent_descriptor::AgentDescriptorBuilder;
use betterlite_rate_limit::limiter_records::{
    PROJECT_OTPM_DESCRIPTOR_KEY as V3_PROJECT_OTPM_DESCRIPTOR_KEY, RateLimitDescriptor,
    RateLimitDescriptorRateLimit, RateLimitResponse, RateLimitStatus, RateLimitType,
    ReservationWindowIdentity, create_rate_limit_keys as v3_create_rate_limit_keys,
};
use betterlite_rate_limit::model_descriptors::ModelDescriptorBuilder;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use betterlite_rate_limit::request_scopes::RequestScopeBuilder;
use betterlite_rate_limit::request_scopes::deployment_health::DeploymentHealthPolicy;
use betterlite_rate_limit::request_scopes::key_scopes::{
    ScopeInputs, create_rate_limit_descriptors,
};
use betterlite_rate_limit::token_estimation::output_cap::{
    no_max_tokens_output_floor, output_candidate_count,
};
use indexmap::IndexMap;
use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
#[derive(Clone)]
pub struct HookDescriptorSource(pub Arc<RateLimitPreCallHook>);
impl HookDescriptorSource {
    fn scope_builder(&self) -> RequestScopeBuilder<'_> {
        let hook = self.0.as_ref();
        let window_size = hook.assembly.settings.window_size;
        RequestScopeBuilder {
            window_size,
            model: ModelDescriptorBuilder {
                window_size,
                resolver: Box::new(SharedModelGroups(Arc::clone(&hook.model_groups))),
            },
            agents: AgentDescriptorBuilder {
                window_size,
                registry: hook.agents.as_ref(),
            },
            health: DeploymentHealthPolicy {
                source: hook.health.as_ref(),
                error_threshold_per_minute: hook.error_threshold_per_minute,
            },
            tag_resolver: hook.tags.as_ref(),
        }
    }
}
impl BatchLimiterSource for HookDescriptorSource {
    type Error = LimiterPortError;
    const PROJECT_OTPM_DESCRIPTOR_KEY: &'static str = V3_PROJECT_OTPM_DESCRIPTOR_KEY;
    fn descriptors_for(
        &self,
        auth: &UserAPIKeyAuth,
        data: &RequestData,
    ) -> Result<Vec<BatchLimitDescriptor>, LimiterPortError> {
        hook_descriptors(self, auth, data)
    }
    fn project_io_for(
        &self,
        auth: &UserAPIKeyAuth,
        model: &str,
        out: &mut Vec<BatchLimitDescriptor>,
    ) {
        let builder = self.scope_builder();
        let mut descriptors = Vec::new();
        builder
            .model
            .project_io_descriptors(auth, Some(model), &mut descriptors);
        out.extend(descriptors.into_iter().map(rate_limit_to_batch_descriptor));
    }
    fn candidate_count(&self, body: &RequestData) -> i64 {
        output_candidate_count(body, None)
    }
    fn output_floor(&self, min_configured_otpm_limit: Option<i64>) -> i64 {
        no_max_tokens_output_floor(min_configured_otpm_limit)
    }
}
fn hook_descriptors(
    source: &HookDescriptorSource,
    auth: &UserAPIKeyAuth,
    data: &RequestData,
) -> Result<Vec<BatchLimitDescriptor>, LimiterPortError> {
    let inputs = ScopeInputs {
        auth,
        data,
        rpm_limit_type: None,
        tpm_limit_type: None,
        model_has_failures: false,
        call_type: None,
    };
    let converted = create_rate_limit_descriptors(&source.scope_builder(), &inputs)?
        .into_iter()
        .map(rate_limit_to_batch_descriptor);
    Ok(converted.collect())
}
fn rate_limit_to_batch_descriptor(descriptor: RateLimitDescriptor) -> BatchLimitDescriptor {
    BatchLimitDescriptor {
        key: descriptor.key,
        value: descriptor.value,
        rate_limit: descriptor.rate_limit.map(batch_descriptor_limit),
    }
}
fn batch_descriptor_limit(limit: RateLimitDescriptorRateLimit) -> BatchDescriptorRateLimit {
    BatchDescriptorRateLimit {
        requests_per_unit: limit.requests_per_unit,
        tokens_per_unit: limit.tokens_per_unit,
        max_parallel_requests: limit.max_parallel_requests,
        window_size: limit.window_size,
    }
}
#[derive(Clone)]
pub struct PreCallBatchLimiter(
    pub Arc<RateLimitPreCallHook>,
    pub Arc<BatchLimitDescriptors<HookDescriptorSource, RouterCredentials>>,
);
impl PreCallBatchLimiter {
    #[must_use]
    pub fn new(hook: Arc<RateLimitPreCallHook>) -> Self {
        let service = Arc::new(BatchLimitDescriptors {
            settings: batch_limit_descriptors::Settings::default(),
            limiter: HookDescriptorSource(Arc::clone(&hook)),
            credentials: Some(RouterCredentials(hook.router.clone())),
            limits: ApiLimits::default(),
            warned_unsupported_model_skip: AtomicBool::new(false),
        });
        Self(hook, service)
    }
}
impl BatchCounterLimiter for PreCallBatchLimiter {
    type Error = LimiterPortError;
    fn base_descriptors(
        &self,
        auth: &UserAPIKeyAuth,
        data: &RequestData,
    ) -> Result<Vec<BatchLimitDescriptor>, LimiterPortError> {
        let principal = principal_from_auth(auth)?;
        let input = BatchLimitDescriptorsInput {
            principal,
            calls: vec![BatchLimitCall::CreateRateLimitDescriptors { data: data.clone() }],
        };
        let result = self
            .1
            .run(&input)
            .map_err(|error| LimiterPortError::Descriptors(Box::new(error)))?;
        let Some(BatchLimitAnswer::CreateRateLimitDescriptors { descriptors }) =
            result.answers.into_iter().next()
        else {
            return Err(LimiterPortError::UnexpectedAnswer);
        };
        Ok(descriptors)
    }
    fn project_io_descriptors(
        &self,
        auth: &UserAPIKeyAuth,
        per_model_usage: &IndexMap<String, BatchModelUsage>,
    ) -> (Vec<BatchLimitDescriptor>, Vec<BatchDescriptorIncrements>) {
        let Ok(principal) = principal_from_auth(auth) else {
            return (Vec::new(), Vec::new());
        };
        let input = BatchLimitDescriptorsInput {
            principal,
            calls: vec![BatchLimitCall::CreateProjectIoDescriptors {
                per_model_usage: per_model_usage.clone(),
            }],
        };
        let Ok(result) = self.1.run(&input) else {
            return (Vec::new(), Vec::new());
        };
        let Some(BatchLimitAnswer::CreateProjectIoDescriptors {
            descriptors,
            increments,
        }) = result.answers.into_iter().next()
        else {
            return (Vec::new(), Vec::new());
        };
        (descriptors, increments)
    }
    // ast-grep-ignore: no-long-names
    fn atomic_check_and_increment_by_n(
        &self,
        descriptors: &[BatchLimitDescriptor],
        increments: &[BatchDescriptorIncrements],
    ) -> impl Future<Output = Result<BatchCounterResponse, LimiterPortError>> + Send {
        let hook = Arc::clone(&self.0);
        let raw_descriptors: Vec<RateLimitDescriptor> =
            descriptors.iter().map(batch_to_v3_descriptor).collect();
        let raw_increments: Vec<IncrementAmounts> = increments
            .iter()
            .map(|increment| IncrementAmounts {
                requests: increment.requests,
                tokens: increment.tokens,
            })
            .collect();
        async move {
            let settlement = hook.assembly.settlement();
            let response = settlement
                .atomic_check_and_increment_by_n(&raw_descriptors, &raw_increments)
                .await?;
            batch_response_from_v3(response)
        }
    }
    fn create_rate_limit_keys(
        &self,
        key: &str,
        value: &str,
        rate_limit_type: BatchCounterLimitType,
    ) -> String {
        v3_create_rate_limit_keys(key, value, counter_limit_type_to_v3(rate_limit_type))
    }
}
fn batch_to_v3_descriptor(descriptor: &BatchLimitDescriptor) -> RateLimitDescriptor {
    RateLimitDescriptor {
        key: descriptor.key.clone(),
        value: descriptor.value.clone(),
        rate_limit: descriptor
            .rate_limit
            .as_ref()
            .map(|limit| RateLimitDescriptorRateLimit {
                requests_per_unit: limit.requests_per_unit,
                tokens_per_unit: limit.tokens_per_unit,
                max_parallel_requests: limit.max_parallel_requests,
                window_size: limit.window_size,
            }),
    }
}
fn batch_response_from_v3(
    response: RateLimitResponse,
) -> Result<BatchCounterResponse, LimiterPortError> {
    let overall_code = counter_code(&response.overall_code)?;
    let raw_statuses = response.statuses;
    let mapped = raw_statuses.into_iter().map(batch_status_from_v3);
    let statuses = mapped.collect::<Result<Vec<_>, LimiterPortError>>()?;
    let windows = response.reservation_windows.unwrap_or_default();
    let reservation_windows: BTreeSet<BatchReservationWindow> =
        windows.into_iter().map(batch_window_from_v3).collect();
    Ok(BatchCounterResponse {
        overall_code,
        statuses,
        reservation_windows,
    })
}
fn batch_status_from_v3(status: RateLimitStatus) -> Result<BatchCounterStatus, LimiterPortError> {
    Ok(BatchCounterStatus {
        code: counter_code(&status.code)?,
        current_limit: status.current_limit,
        limit_remaining: status.limit_remaining,
        rate_limit_type: v3_limit_type_to_counter(status.rate_limit_type),
        descriptor_key: status.descriptor_key,
        descriptor_value: status.descriptor_value,
    })
}
const fn batch_window_from_v3(window: ReservationWindowIdentity) -> BatchReservationWindow {
    BatchReservationWindow {
        counter_key: window.counter_key,
        window_start: window.window_start,
        backend: batch_backend_from_v3(window.backend),
    }
}
fn counter_code(code: &str) -> Result<BatchCounterCode, LimiterPortError> {
    match code {
        "OK" => Ok(BatchCounterCode::Ok),
        "OVER_LIMIT" => Ok(BatchCounterCode::OverLimit),
        other => Err(LimiterPortError::UnknownCode(other.to_owned())),
    }
}
const fn counter_limit_type_to_v3(kind: BatchCounterLimitType) -> RateLimitType {
    match kind {
        BatchCounterLimitType::Requests => RateLimitType::Requests,
        BatchCounterLimitType::Tokens => RateLimitType::Tokens,
        BatchCounterLimitType::MaxParallelRequests => RateLimitType::MaxParallelRequests,
    }
}
const fn v3_limit_type_to_counter(kind: RateLimitType) -> BatchCounterLimitType {
    match kind {
        RateLimitType::Requests => BatchCounterLimitType::Requests,
        RateLimitType::Tokens => BatchCounterLimitType::Tokens,
        RateLimitType::MaxParallelRequests => BatchCounterLimitType::MaxParallelRequests,
    }
}
