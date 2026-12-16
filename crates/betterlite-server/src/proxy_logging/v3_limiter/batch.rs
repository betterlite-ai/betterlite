use self::ports::files::{KeyModelAccess, ProviderFileSource};
use self::ports::inputs::InputTokenCounterPort;
use self::ports::limiter::PreCallBatchLimiter;
use self::ports::principal_from_auth;
use self::ports::stash::{SharedReserveStore, SlotBatchStash, TokenApplier};
use self::stages::BatchStages;
use crate::proxy_logging::v3_limiter::ScriptSet;
use crate::proxy_logging::v3_limiter::caches::{UsageCachePorts, UsageLocalStore};
use crate::proxy_logging::v3_limiter::scripts::BatchScripts;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_enqueued_refund::EnqueuedTokenRefund;
use betterlite_core::api::batch_enqueued_reserve::{
    BatchEnqueuedTokenSettings, BatchEnqueuedTokenStore, Monotonic,
};
use betterlite_core::api::batch_input_accounting::error::BatchHttpError;
use betterlite_core::api::batch_input_accounting::ports::{BatchFileSource, BatchModelAccess};
use betterlite_core::api::batch_limit_counters::records::EpochClock;
use betterlite_core::api::batch_output_usage::tokens::BatchTokenCounter;
use betterlite_core::api::batch_precall::input::{
    BatchCreateCall, BatchPrecallCall, BatchPrecallInput,
};
use betterlite_core::api::batch_precall::result::{
    BatchCreateOutcome, BatchDiagnostic, BatchDiagnosticLevel, BatchPrecallResult,
};
use betterlite_core::api::batch_precall::{BatchPrecall, BatchPrecallError};
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json;
use betterlite_rate_limit::fail_closed::RateLimitUnverifiableError;
use betterlite_rate_limit::limiter_assembly::{
    CallTypeRateLimitError, CallTypeRateLimiter, RateLimitCallData,
};
use betterlite_rate_limit::post_call_settlement::batch_enqueued::BatchEnqueuedTokenStore as BatchEnqueuedStore;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use betterlite_rate_limit::request_stash::RequestStashSlot;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Instant, UNIX_EPOCH};
use uuid::Uuid;
pub mod ports;
mod stages;
mod tests;
pub struct BatchShared {
    pub(super) cache: Arc<DualCache<LocalMemoryOps>>,
    pub(super) owner: String,
    pub(super) monotonic: Monotonic,
    pub(super) local_store: Arc<StdMutex<UsageLocalStore>>,
    pub(super) store_scripts: Option<BatchScripts>,
    pub(super) refund_scripts: Option<BatchScripts>,
    pub(super) reserve_scripts: Option<BatchScripts>,
}
impl BatchShared {
    pub(super) fn new(cache: Arc<DualCache<LocalMemoryOps>>, scripts: &ScriptSet) -> Self {
        let started = Instant::now();
        let monotonic: Monotonic = Arc::new(move || started.elapsed().as_secs_f64());
        Self {
            local_store: Arc::new(StdMutex::new(UsageLocalStore {
                cache: Arc::clone(&cache),
            })),
            cache,
            owner: Uuid::new_v4().simple().to_string(),
            monotonic,
            store_scripts: scripts.batch_scripts(),
            refund_scripts: scripts.batch_scripts(),
            reserve_scripts: scripts.batch_scripts(),
        }
    }
}
pub struct BatchRateLimiter<Files, Access> {
    limiter: PreCallBatchLimiter,
    files: Files,
    access: Access,
    counter: Arc<dyn BatchTokenCounter>,
    refunds: EnqueuedTokenRefund<BatchScripts, UsageLocalStore>,
    reserve: SharedReserveStore,
    applier: TokenApplier,
    cache: Arc<DualCache<LocalMemoryOps>>,
    clock: EpochClock,
}
impl<Files, Access> BatchRateLimiter<Files, Access> {
    #[must_use]
    pub fn new(
        hook: Arc<RateLimitPreCallHook>,
        mut shared: BatchShared,
        files: Files,
        access: Access,
        counter: Arc<dyn BatchTokenCounter>,
    ) -> Self {
        let refunds = EnqueuedTokenRefund {
            clock: Arc::clone(&shared.monotonic),
            scripts: shared.refund_scripts.take(),
            store: Arc::clone(&shared.local_store),
            owner: shared.owner.clone(),
            settings: BatchEnqueuedTokenSettings::default(),
            limits: ApiLimits::default(),
        };
        let cache = Arc::clone(&shared.cache);
        let reserve = SharedReserveStore(Arc::new(BatchEnqueuedTokenStore {
            clock: Arc::clone(&shared.monotonic),
            scripts: shared.reserve_scripts.take(),
            counters: Arc::new(StdMutex::new(UsageCachePorts {
                cache: Arc::clone(&cache),
            })),
            owner: shared.owner.clone(),
            settings: BatchEnqueuedTokenSettings::default(),
        }));
        let applier = TokenApplier(Arc::clone(&hook.assembly.adjustments));
        let clock = epoch_clock(&hook);
        Self {
            limiter: PreCallBatchLimiter::new(hook),
            files,
            access,
            counter,
            refunds,
            reserve,
            applier,
            cache,
            clock,
        }
    }
}
fn epoch_clock(hook: &RateLimitPreCallHook) -> EpochClock {
    let epoch = Arc::clone(&hook.assembly.clock);
    Arc::new(move || {
        let since = epoch.current_time().duration_since(UNIX_EPOCH);
        since.unwrap_or_default().as_secs_f64()
    })
}
pub(super) fn install_batch_limiter(
    hook: &Arc<RateLimitPreCallHook>,
    mut shared: BatchShared,
) -> Arc<dyn BatchEnqueuedStore> {
    let store = super::build_batch_store(&mut shared);
    let limiter = BatchRateLimiter::new(
        Arc::clone(hook),
        shared,
        ProviderFileSource::default(),
        KeyModelAccess,
        Arc::new(InputTokenCounterPort {
            counter: Arc::clone(&hook.input_tokens),
        }),
    );
    hook.assembly.set_batch_limiter(Arc::new(limiter));
    store
}
#[async_trait::async_trait]
impl<Files, Access> CallTypeRateLimiter for BatchRateLimiter<Files, Access>
where
    Files: BatchFileSource,
    Access: BatchModelAccess<Error = Infallible>,
{
    async fn async_pre_call_hook(
        &self,
        user_api_key_dict: &UserAPIKeyAuth,
        data: &RateLimitCallData,
        call_type: CallType,
        stash: &RequestStashSlot,
    ) -> Result<(), CallTypeRateLimitError> {
        let principal = principal_from_auth(user_api_key_dict)
            .map_err(|error| unverifiable(500_u16, &error.to_string()))?;
        let serialized = serde_json::to_string(&call_type)
            .map_err(|error| unverifiable(500_u16, &error.to_string()))?;
        let input = BatchPrecallInput {
            call: BatchPrecallCall::Create(BatchCreateCall {
                call_type: serialized.trim_matches('"').to_owned(),
                principal,
                data: data.clone(),
            }),
        };
        let slot_stash = Arc::new(SlotBatchStash(stash.clone()));
        let stages = BatchStages(self, Arc::clone(&slot_stash));
        let ports = UsageCachePorts {
            cache: Arc::clone(&self.cache),
        };
        let precall = BatchPrecall {
            stages: &stages,
            stash: slot_stash.as_ref(),
            refunds: &self.refunds,
            applier: &self.applier,
            memory: &ports,
            remote: Some(&ports),
            verbose_stdout: false,
            clock: Arc::clone(&self.clock),
            limits: ApiLimits::default(),
        };
        precall_result(precall.run(&input).await).map_err(|error| *error)
    }
}
fn precall_result(
    result: Result<BatchPrecallResult, BatchPrecallError>,
) -> Result<(), Box<CallTypeRateLimitError>> {
    match result {
        Ok(BatchPrecallResult::Create(created)) => {
            log_diagnostics(&created.diagnostics);
            match created.outcome {
                BatchCreateOutcome::Passed => Ok(()),
                BatchCreateOutcome::Rejected(error) => {
                    Err(Box::new(CallTypeRateLimitError::RateLimited(*error)))
                }
                BatchCreateOutcome::Raised(http) => Err(Box::new(
                    CallTypeRateLimitError::Unverifiable(http_to_unverifiable(http)),
                )),
            }
        }
        Ok(
            BatchPrecallResult::CreateFailure(_)
            | BatchPrecallResult::Retrieve(_)
            | BatchPrecallResult::TerminalRetrieve(_),
        ) => Err(Box::new(unverifiable(
            500_u16,
            "unexpected batch hook result",
        ))),
        Err(error) => Err(Box::new(unverifiable(400_u16, &error.to_string()))),
    }
}
fn log_diagnostics(diagnostics: &[BatchDiagnostic]) {
    for diagnostic in diagnostics {
        match diagnostic.level {
            BatchDiagnosticLevel::Debug => tracing::debug!("{}", diagnostic.message),
            BatchDiagnosticLevel::Error => tracing::error!("{}", diagnostic.message),
        }
    }
}
pub(super) fn unverifiable(status_code: u16, message: &str) -> CallTypeRateLimitError {
    CallTypeRateLimitError::Unverifiable(RateLimitUnverifiableError {
        status_code,
        detail: BTreeMap::from([(String::from("error"), message.to_owned())]),
    })
}
fn http_to_unverifiable(http: BatchHttpError) -> RateLimitUnverifiableError {
    let detail = match http.detail {
        Json::Object(fields) => fields
            .into_iter()
            .map(|(key, value)| (key, json_scalar_text(&value)))
            .collect(),
        other @ Json::Null
        | other @ Json::Bool(_)
        | other @ Json::Number(_)
        | other @ Json::Text(_)
        | other @ Json::List(_) => {
            BTreeMap::from([(String::from("error"), json_scalar_text(&other))])
        }
    };
    RateLimitUnverifiableError {
        status_code: http.status,
        detail,
    }
}
fn json_scalar_text(value: &Json) -> String {
    match value {
        Json::Text(text) => text.clone(),
        Json::Null => String::new(),
        Json::Bool(flag) => flag.to_string(),
        Json::Number(number) => number.to_string(),
        Json::List(_) | Json::Object(_) => serde_json::to_string(value).unwrap_or_default(),
    }
}
