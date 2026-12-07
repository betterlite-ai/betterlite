use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use futures_util::future::join_all;
use thiserror::Error;
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout_at};

use crate::router_predicates::JsonMap;

// a probe is speculative work on the request's own path, so the fan-out never opens more than this at once
pub const PROBE_CONCURRENCY: usize = 8;

// RouterErrors' values: a bare ValueError naming one of them is the owner saying nothing here can serve
const ROUTER_ERROR_MARKERS: [&str; 8] = [
    "Deployment over user-defined ratelimit.",
    "Deployment has all max_parallel_requests slots in use.",
    "No deployments available for selected model",
    "All deployments for selected model are in cooldown",
    "Not allowed to access model due to tags configuration",
    "No deployments available - crossed budget",
    "There are no healthy deployments for this model",
    "Every deployment for it is a strategy router marker (auto_router/...), which is not a callable model, and no pre-routing strategy selected a deployment for this request",
];

// the router's own eligibility question, asked on a copy of the routing bookkeeping it will pop
pub struct EligibilityProbe<'request> {
    pub model_group: &'request str,
    pub messages: Option<&'request [Message]>,
    pub input: Option<&'request Json>,
    pub request_kwargs: &'request mut JsonMap,
    // async_get_healthy_deployments' flag: the owner must know this call is speculative
    pub health_check_probe: bool,
}

#[derive(Debug, Error)]
pub enum EligibilityError {
    #[error("no healthy deployment serves {model_group}")]
    NoHealthyDeployments { model_group: String },
    #[error("the router rejected the probe for {model_group}")]
    BadRequest { model_group: String },
    #[error("the context window rejects the probe for {model_group}")]
    ContextWindowExceeded { model_group: String },
    #[error("every deployment for {model_group} is in cooldown")]
    RateLimited { model_group: String },
    #[error("every deployment for {model_group} is over its request limit")]
    RateLimitedBasic { model_group: String },
    #[error("the router exhausted {model_group}: {message}")]
    ValueError {
        model_group: String,
        message: String,
    },
    #[error("the probe for {model_group} failed: {message}")]
    Unknown {
        model_group: String,
        message: String,
    },
}

// async_get_healthy_deployments as the health gate asks it: B366 supplies the real router
#[async_trait]
pub trait GroupEligibility: Send + Sync {
    async fn can_serve(&self, probe: EligibilityProbe<'_>) -> Result<bool, EligibilityError>;
}

pub(crate) struct ProbeBatch<'probe> {
    pub(crate) messages: Option<&'probe [Message]>,
    pub(crate) input: Option<&'probe Json>,
    pub(crate) request_kwargs: &'probe JsonMap,
    pub(crate) deadline: Option<Instant>,
}

// asyncio.gather over the peers, bounded by the semaphore and the caller's remaining deadline
pub(crate) async fn can_serve_all(
    eligibility: &dyn GroupEligibility,
    groups: &[&str],
    batch: &ProbeBatch<'_>,
) -> Vec<bool> {
    let semaphore = Arc::new(Semaphore::new(PROBE_CONCURRENCY));
    let probes = groups.iter().map(|listed| {
        let bounded = Arc::clone(&semaphore);
        let name = *listed;
        async move { probe_group(eligibility, name, batch, &bounded).await }
    });
    join_all(probes).await
}

async fn probe_group(
    eligibility: &dyn GroupEligibility,
    group: &str,
    batch: &ProbeBatch<'_>,
    semaphore: &Semaphore,
) -> bool {
    let run = async {
        let Ok(_permit) = semaphore.acquire().await else {
            return true;
        };
        let mut snapshot = batch.request_kwargs.clone();
        let probe = EligibilityProbe {
            model_group: group,
            messages: batch.messages,
            input: batch.input,
            request_kwargs: &mut snapshot,
            health_check_probe: true,
        };
        match eligibility.can_serve(probe).await {
            Ok(live) => live,
            Err(
                EligibilityError::NoHealthyDeployments { .. }
                | EligibilityError::BadRequest { .. }
                | EligibilityError::ContextWindowExceeded { .. }
                | EligibilityError::RateLimited { .. }
                | EligibilityError::RateLimitedBasic { .. },
            ) => false,
            Err(EligibilityError::ValueError { message, .. }) => !ROUTER_ERROR_MARKERS
                .iter()
                .any(|marker| message.contains(*marker)),
            Err(EligibilityError::Unknown { .. }) => true,
        }
    };
    let Some(deadline) = batch.deadline else {
        return run.await;
    };
    timeout_at(deadline, run).await.unwrap_or(true)
}
