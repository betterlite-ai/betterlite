use super::BatchRateLimiter;
use super::ports::LimiterPortError;
use super::ports::stash::SlotBatchStash;
use crate::proxy_logging::v3_limiter::caches::UsageCachePorts;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_enqueued_reserve::BatchEnqueuedTokenScope;
use betterlite_core::api::batch_enqueued_reserve::store::BatchEnqueuedReserveError;
use betterlite_core::api::batch_input_accounting::calls::BatchAccountingCallError;
use betterlite_core::api::batch_input_accounting::error::{
    BatchHttpError, BatchInputAccountingError,
};
use betterlite_core::api::batch_input_accounting::input::{
    BatchInputAccountingInput, BatchInputProvider,
};
use betterlite_core::api::batch_input_accounting::ports::{BatchFileSource, BatchModelAccess};
use betterlite_core::api::batch_input_accounting::result::BatchInputAccountingResult;
use betterlite_core::api::batch_input_accounting::service::BatchInputAccounting;
use betterlite_core::api::batch_limit_counters::input::{
    BatchLimitCounterCall, BatchLimitCountersInput,
};
use betterlite_core::api::batch_limit_counters::ports::BatchCounterStash;
use betterlite_core::api::batch_limit_counters::records::{
    BatchFileUsage, BatchLimitCounterAnswer,
};
use betterlite_core::api::batch_limit_counters::{BatchLimitCounters, BatchLimitCountersError};
use betterlite_core::api::batch_limit_descriptors::answer::BatchLimitAnswer;
use betterlite_core::api::batch_limit_descriptors::descriptors::BatchLimitDescriptor;
use betterlite_core::api::batch_limit_descriptors::input::{
    BatchLimitCall, BatchLimitDescriptorsInput, BatchLimitPrincipal,
};
use betterlite_core::api::batch_precall::ports::{
    BatchAccountRequest, BatchPrecallSkip, BatchPrecallStages,
};
use betterlite_core::api::request_destination::RequestData;
use betterlite_error::rate_limit::ProxyRateLimitError;
use betterlite_models::decisions::Json;
use betterlite_rate_limit::fail_closed::RateLimitUnverifiableError;
use std::{collections::BTreeMap, convert::Infallible, error::Error, future::Future, sync::Arc};
type CounterFailure =
    BatchLimitCountersError<LimiterPortError, BatchEnqueuedReserveError, Infallible>;
type AccountingFailure<FilesError> = BatchInputAccountingError<
    BatchAccountingCallError<LimiterPortError, Infallible>,
    FilesError,
    Infallible,
>;
#[derive(Debug, thiserror::Error)]
pub(crate) enum StageError<FilesError>
where
    FilesError: Error + Send + Sync + 'static,
{
    #[error("{0}")]
    Counter(#[source] Box<CounterFailure>),
    #[error("{0}")]
    Descriptor(#[source] Box<LimiterPortError>),
    #[error("{0}")]
    Accounting(#[source] Box<AccountingFailure<FilesError>>),
    #[error("unsupported batch file provider `{0}`")]
    UnsupportedProvider(Box<str>),
    #[error("unexpected batch stage answer")]
    Unexpected,
}
impl<FilesError> StageError<FilesError>
where
    FilesError: Error + Send + Sync + 'static,
{
    fn http(&self) -> Option<BatchHttpError> {
        match self {
            Self::Counter(failure) => counter_http(failure),
            Self::Descriptor(error) => error.unverifiable().map(unverifiable_http),
            Self::Accounting(error) => error.http().cloned(),
            Self::UnsupportedProvider(_) | Self::Unexpected => None,
        }
    }
}
fn counter_http(error: &CounterFailure) -> Option<BatchHttpError> {
    match error {
        BatchLimitCountersError::Limits(limiter) => limiter.unverifiable().map(unverifiable_http),
        BatchLimitCountersError::Principal(_)
        | BatchLimitCountersError::Boundary(_)
        | BatchLimitCountersError::Rejection(_)
        | BatchLimitCountersError::Store(_)
        | BatchLimitCountersError::Window(_) => None,
    }
}
fn unverifiable_http(error: &RateLimitUnverifiableError) -> BatchHttpError {
    let detail = error
        .detail
        .iter()
        .map(|(key, value)| (key.clone(), Json::Text(value.clone())))
        .collect();
    BatchHttpError {
        status: error.status_code,
        detail: Json::Object(detail),
    }
}
pub(crate) struct BatchStages<'limiter, Files, Access>(
    pub(crate) &'limiter BatchRateLimiter<Files, Access>,
    pub(crate) Arc<SlotBatchStash>,
);
impl<Files: BatchFileSource, Access: BatchModelAccess> BatchPrecallStages
    for BatchStages<'_, Files, Access>
{
    type Error = StageError<Files::Error>;
    fn should_skip(
        &self,
        principal: &BatchLimitPrincipal,
        data: &RequestData,
        has_enqueued_scopes: bool,
    ) -> Result<BatchPrecallSkip, Self::Error> {
        let input = BatchLimitDescriptorsInput {
            principal: principal.clone(),
            calls: vec![BatchLimitCall::ShouldSkip {
                data: data.clone(),
                has_enqueued_scopes,
            }],
        };
        let result = self.0.limiter.1.run(&input).map_err(|error| {
            let port = LimiterPortError::Descriptors(Box::new(error));
            StageError::Descriptor(Box::new(port))
        })?;
        let mut answers = result.answers.into_iter();
        let Some(BatchLimitAnswer::ShouldSkip { skip, descriptors }) = answers.next() else {
            return Err(StageError::Unexpected);
        };
        Ok(BatchPrecallSkip { skip, descriptors })
    }
    fn account(
        &self,
        principal: &BatchLimitPrincipal,
        request: &BatchAccountRequest<'_>,
    ) -> impl Future<Output = Result<BatchFileUsage, Self::Error>> + Send {
        async move {
            let provider = request.custom_llm_provider;
            let provider_kind = match provider {
                "openai" => BatchInputProvider::Openai,
                "azure" => BatchInputProvider::Azure,
                "vertex_ai" => BatchInputProvider::VertexAi,
                _ => {
                    return Err(StageError::UnsupportedProvider(
                        provider.to_owned().into_boxed_str(),
                    ));
                }
            };
            let accounting = BatchInputAccounting {
                calls: self.0.limiter.1.as_ref(),
                files: &self.0.files,
                access: &self.0.access,
                counter: self.0.counter.as_ref(),
                limits: ApiLimits::default(),
            };
            let input = BatchInputAccountingInput {
                file_id: request.file_id.to_owned(),
                custom_llm_provider: provider_kind,
                caller: Some(principal.clone()),
                data: request.data.clone(),
                descriptors: request.descriptors.map(Vec::from).unwrap_or_default(),
            };
            let result = Box::pin(accounting.run(&input))
                .await
                .map_err(|error| StageError::Accounting(Box::new(error)))?;
            Ok(file_usage(result))
        }
    }
    fn reserve(
        &self,
        principal: &BatchLimitPrincipal,
        data: &RequestData,
        usage: &BatchFileUsage,
        scopes: &[BatchEnqueuedTokenScope],
    ) -> impl Future<Output = Result<Option<Box<ProxyRateLimitError>>, Self::Error>> + Send {
        let call = BatchLimitCounterCall::ReserveBatchEnqueuedTokens {
            data: data.clone(),
            batch_usage: usage.clone(),
            scopes: scopes.to_vec(),
        };
        async move {
            let answer = run_counters(self.0, &self.1, principal, call).await?;
            let BatchLimitCounterAnswer::ReserveBatchEnqueuedTokens { rejection } = answer else {
                return Err(StageError::Unexpected);
            };
            Ok(rejection)
        }
    }
    fn charge(
        &self,
        principal: &BatchLimitPrincipal,
        data: &RequestData,
        usage: &BatchFileUsage,
        descriptors: Option<&[BatchLimitDescriptor]>,
    ) -> impl Future<Output = Result<Option<Box<ProxyRateLimitError>>, Self::Error>> + Send {
        run_charge(self, principal, data, usage, descriptors)
    }
    fn http(&self, error: &Self::Error) -> Option<BatchHttpError> {
        error.http()
    }
}
async fn run_charge<Files, Access>(
    stages: &BatchStages<'_, Files, Access>,
    principal: &BatchLimitPrincipal,
    data: &RequestData,
    usage: &BatchFileUsage,
    descriptors: Option<&[BatchLimitDescriptor]>,
) -> Result<Option<Box<ProxyRateLimitError>>, StageError<Files::Error>>
where
    Files: BatchFileSource,
    Access: BatchModelAccess,
{
    let call = BatchLimitCounterCall::CheckAndIncrementBatchCounters {
        data: data.clone(),
        batch_usage: usage.clone(),
        descriptors: descriptors.map(<[BatchLimitDescriptor]>::to_vec),
    };
    let answer = run_counters(stages.0, &stages.1, principal, call).await?;
    let BatchLimitCounterAnswer::CheckAndIncrementBatchCounters { rejection } = answer else {
        return Err(StageError::Unexpected);
    };
    Ok(rejection)
}
fn file_usage(result: BatchInputAccountingResult) -> BatchFileUsage {
    let per_model_usage = result
        .per_model_usage
        .into_iter()
        .map(|(model, row)| {
            let fields = BTreeMap::from([
                (String::from("total_tokens"), row.total_tokens),
                (String::from("output_tokens"), row.output_tokens),
                (String::from("request_count"), row.request_count),
            ]);
            (model, fields)
        })
        .collect();
    BatchFileUsage {
        total_tokens: result.total_tokens,
        request_count: result.request_count,
        output_tokens: result.output_tokens,
        per_model_usage,
    }
}
async fn run_counters<Files, Access>(
    limiter: &BatchRateLimiter<Files, Access>,
    stash: &Arc<SlotBatchStash>,
    principal: &BatchLimitPrincipal,
    call: BatchLimitCounterCall,
) -> Result<BatchLimitCounterAnswer, StageError<Files::Error>>
where
    Files: BatchFileSource,
    Access: BatchModelAccess,
{
    let concrete_stash = Arc::clone(stash);
    let counter_stash: Arc<dyn BatchCounterStash> = concrete_stash;
    let counters = BatchLimitCounters {
        clock: Arc::clone(&limiter.clock),
        limiter: limiter.limiter.clone(),
        store: limiter.reserve.clone(),
        cache: UsageCachePorts {
            cache: Arc::clone(&limiter.cache),
        },
        stash: counter_stash,
        resolver: Arc::clone(&limiter.limiter.0.native),
        router: limiter.limiter.0.router.clone(),
        window_size: limiter.limiter.0.assembly.settings.window_size,
        limits: ApiLimits::default(),
    };
    let input = BatchLimitCountersInput {
        principal: principal.clone(),
        calls: vec![call],
    };
    let result = Box::pin(counters.run(&input))
        .await
        .map_err(|error| StageError::Counter(Box::new(error)))?;
    let first = result.answers.into_iter().next();
    first.ok_or(StageError::Unexpected)
}
