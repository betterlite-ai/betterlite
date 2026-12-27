use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::responses_usage::Usage;
use betterlite_models::decisions::Json;
use betterlite_tokenizer::reservation::RequestBody;
use futures_util::FutureExt as _;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use crate::io_token_reservations::clock::ROUTING_ARGS_TTL_SECONDS;
use crate::io_token_reservations::counter::{CountObservation, IoCounter};
use crate::io_token_reservations::error::IoPreCallError;
use crate::io_token_reservations::limits::IoDeployment;
use crate::io_token_reservations::reservation::{
    IoReservation, clear_reservation, read_reservation,
};
use crate::io_token_reservations::service::IoTokenReservations;
use crate::io_token_reservations::usage::{ReconcileUsage, UsageTokens, resolve_reconcile_usage};
use crate::model_rate_limits::service::{IoTokenReservationHook, ModelRateLimits, SuccessUsage};
use crate::router_core::error::RoutingError;
use crate::router_core::services::RouteServices;
use crate::routing_retries::attempt::{AttemptFailure, AttemptRequest};

mod tests;

#[derive(Clone, Copy, Debug)]
pub enum Outcome {
    Failure,
    Success(ReconcileUsage),
}

// Only the server's stash is trusted. Take both channels before the first await so callbacks cannot replay it.
pub async fn settle(counter: &dyn IoCounter, request: &mut RequestBody, outcome: Outcome) {
    let Some(held) = read_reservation(request) else {
        return;
    };
    if held.itpm_key.is_none() && held.otpm_key.is_none() {
        return;
    }
    clear_reservation(request);
    apply(counter, held, outcome).await;
}

async fn apply(counter: &dyn IoCounter, held: IoReservation, outcome: Outcome) {
    let actual = match outcome {
        Outcome::Failure => None,
        Outcome::Success(resolved) => {
            if !resolved.usage_resolved {
                tracing::debug!("usage missing, retaining the estimated token counts");
                return;
            }
            Some(resolved)
        }
    };
    let channels = [
        (
            held.itpm_key,
            held.itpm_reserved,
            actual.map(|counts| counts.billable_input),
        ),
        (
            held.otpm_key,
            held.otpm_reserved,
            actual.map(|counts| counts.completion_tokens),
        ),
    ];
    for (key, reserved, used) in channels {
        if let Some(name) = key {
            adjust(counter, &name, reserved, used).await;
        }
    }
}

async fn adjust(counter: &dyn IoCounter, key: &str, reserved: i64, used: Option<i64>) {
    let delta = used.map_or_else(
        || reserved.max(0).saturating_neg(),
        |tokens| tokens.saturating_sub(reserved),
    );
    if delta == 0 {
        return;
    }
    let observed = counter
        .increment_counter(key, delta, ROUTING_ARGS_TTL_SECONDS)
        .await;
    if let CountObservation::Overflow | CountObservation::Unavailable = observed {
        tracing::warn!(?observed, delta, "unable to adjust a token reservation");
    }
}

struct Hook {
    reservations: Arc<IoTokenReservations>,
    tasks: TaskTracker,
    pending: Mutex<Option<IoReservation>>,
}

impl Hook {
    fn finish(&self, outcome: Outcome) -> impl Future<Output = ()> + Send + use<> {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let counter = Arc::clone(&self.reservations.counter);
        async move {
            if let Some(held) = pending {
                apply(counter.as_ref(), held, outcome).await;
            }
        }
    }

    // A local settle completes synchronously. A Redis write outlives a cancelled transport.
    fn finish_now(&self, request: &mut RequestBody, outcome: Outcome) {
        clear_reservation(request);
        let mut finishing = Box::pin(self.finish(outcome));
        if finishing.as_mut().now_or_never().is_none() {
            match Handle::try_current() {
                Ok(runtime) => {
                    self.tasks.spawn_on(finishing, &runtime);
                }
                Err(error) => tracing::warn!(%error, "no runtime to finish the token refund"),
            }
        }
    }
}

#[async_trait]
impl IoTokenReservationHook for Hook {
    async fn reserve(
        &self,
        deployment: &IoDeployment<'_>,
        request: &mut RequestBody,
    ) -> Result<Option<IoReservation>, IoPreCallError> {
        self.finish(Outcome::Failure).await;
        clear_reservation(request);
        let reservation = self
            .reservations
            .pre_call_check(deployment, request)
            .await?;
        if let Some(held) = &reservation {
            // Only the guard follows this attempt into a stream, never the caller's mutable metadata.
            clear_reservation(request);
            *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = Some(held.clone());
        }
        Ok(reservation)
    }

    fn reconcile(&self, request: &mut RequestBody, usage: ReconcileUsage) {
        self.finish_now(request, Outcome::Success(usage));
    }

    async fn async_reconcile(&self, request: &mut RequestBody, usage: ReconcileUsage) {
        clear_reservation(request);
        self.finish(Outcome::Success(usage)).await;
    }

    fn refund(&self, request: &mut RequestBody) {
        self.finish_now(request, Outcome::Failure);
    }

    async fn async_refund(&self, request: &mut RequestBody) {
        clear_reservation(request);
        self.finish(Outcome::Failure).await;
    }
}

// Normalization fills missing counts with zero, so retain the reported fields for presence checks.
pub struct FinalUsage<'usage> {
    pub normalized: &'usage Usage,
    pub reported: Option<&'usage Json>,
    pub logged: Option<UsageTokens>,
}

pub struct Attempt {
    check: ModelRateLimits,
    hook: Arc<Hook>,
}

impl RouteServices for Attempt {
    fn model_rate_limits(&self) -> Option<&ModelRateLimits> {
        Some(&self.check)
    }
}

impl Attempt {
    pub fn bind<F>(
        reservations: Arc<IoTokenReservations>,
        tasks: TaskTracker,
        build: F,
    ) -> Option<Self>
    where
        F: FnOnce(Arc<dyn IoTokenReservationHook>) -> Option<ModelRateLimits>,
    {
        let hook = Arc::new(Hook {
            reservations,
            tasks,
            pending: Mutex::default(),
        });
        let callback = Arc::clone(&hook);
        let check = build(callback)?;
        Some(Self { check, hook })
    }

    // One B017 pick and transport. A stale stream may still hold the previous deployment's keys.
    pub async fn run<F, T>(
        &self,
        request: &AttemptRequest<'_>,
        call: F,
    ) -> Result<T, AttemptFailure>
    where
        F: Future<Output = Result<T, AttemptFailure>> + Send,
        T: Send,
    {
        self.hook.finish(Outcome::Failure).await;
        let answer = request
            .cancellation
            .run_until_cancelled(call)
            .await
            .unwrap_or_else(|| Err(AttemptFailure::Routing(Box::new(RoutingError::Cancelled))));
        if answer.is_err() {
            self.hook.finish(Outcome::Failure).await;
        }
        answer
    }

    pub async fn success(
        self,
        usage: &FinalUsage<'_>,
        model_id: Option<&str>,
        model: Option<&str>,
    ) {
        let reported = usage.reported.and_then(UsageTokens::from_usage);
        let resolved = resolve_reconcile_usage(reported, usage.logged);
        self.hook.finish(Outcome::Success(resolved)).await;
        let totals = SuccessUsage {
            model_id,
            model,
            total_tokens: usage.normalized.total_tokens,
        };
        self.check.async_log_success_event(&totals).await;
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.hook.refund(&mut RequestBody::new());
    }
}
