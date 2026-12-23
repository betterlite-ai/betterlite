use betterlite_db::autorouter_drain::{AutoRouterDrain, TurnWriter};
use betterlite_db::autorouter_facts::AutorouterFactsError;
use betterlite_db::autorouter_facts::session::bounded_session_id;
use betterlite_db::autorouter_facts::turn::{TurnPayload, turn_transaction};
use betterlite_db::autorouter_turn_sql::transaction::AutoRouterTurnTransaction;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::auxiliary_repository::session::AutoRouterSessionRepository;
use betterlite_db::baseline::flush::FLUSH_DEADLINE;
use betterlite_db::baseline::flush::queue::QueueError;
use betterlite_db::baseline::records::canonical::serialize_record;
use betterlite_db::baseline::records::{
    BaselineAccountingRecord, DailyBaselineAttribution, RecordDecodeError, decode_baseline_record,
};
use betterlite_db::managed_resource_rows::autorouter::AutoRouterSession;
use betterlite_db::request_usage::AutorouterQueues;
use betterlite_db::request_usage::baseline_capture::{
    BASELINE_QUEUE_LIMIT, CapturedBaselineError, CapturedBaselineObservation,
    decode_captured_baseline,
};
use betterlite_db::request_usage::queues::{UsageQueue, UsageQueueError};
use betterlite_db::spend_log_storage::rows::MAX_LOGS_PER_INTERVAL;
use betterlite_logging::fields::status::LoggingStatus;
use betterlite_logging::spend_metadata::records::SpendLogsMetadata;
use betterlite_models::decisions::Json;
use betterlite_models::savings_evidence::error::SavingsEvidenceError;
use betterlite_models::savings_evidence::numeric::RoutingDecision;
use betterlite_models::savings_evidence::snapshot::CostBreakdown;
use betterlite_models::savings_pricing::compare::{SnapshotInput, baseline_cost_snapshot};
use betterlite_router::routing_baselines::collector::CapturedObservation;
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use tokio::time::error::Elapsed;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

mod tests;

#[derive(Debug, thiserror::Error)]
pub enum RollupError {
    #[error("invalid auto-router logging evidence")]
    Evidence(#[from] serde_json::Error),
    #[error(transparent)]
    Facts(#[from] AutorouterFactsError),
    #[error(transparent)]
    Queue(#[from] UsageQueueError),
    #[error("auto-router queue admission timed out")]
    Timeout(#[from] Elapsed),
    #[error("session drain cancelled before dequeue")]
    Cancelled,
    #[error(transparent)]
    Capture(#[from] CapturedBaselineError),
    #[error(transparent)]
    Snapshot(#[from] SavingsEvidenceError),
    #[error(transparent)]
    Record(#[from] RecordDecodeError),
    #[error(transparent)]
    Observation(#[from] QueueError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    Excluded,
    Observed,
    Queued,
    Retained,
}

// The spend writer has already priced the request and replaced the credential with its key hash.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LoggedTurn {
    pub request_id: String,
    pub status: LoggingStatus,
    #[serde(default, rename = "api_key")]
    pub key_hash: String,
    #[serde(default)]
    pub user: String,
    pub session_id: Option<String>,
    pub model: String,
    pub model_group: Option<String>,
    #[serde(rename = "startTime")]
    pub start_time: String,
    #[serde(default)]
    pub prompt_tokens: i64,
    #[serde(default)]
    pub completion_tokens: i64,
    #[serde(
        default,
        serialize_with = "rust_decimal::serde::arbitrary_precision::serialize"
    )]
    pub spend: Decimal,
    #[serde(
        default,
        serialize_with = "rust_decimal::serde::arbitrary_precision::serialize"
    )]
    pub saved_spend: Decimal,
    pub metadata: SpendLogsMetadata,
}

impl LoggedTurn {
    pub fn transaction(&self) -> Result<Option<AutoRouterTurnTransaction>, RollupError> {
        let status = match self.status {
            LoggingStatus::Success => "success",
            LoggingStatus::Failure => "failure",
        };
        let payload = TurnPayload {
            status: Some(status.to_owned()),
            api_key: Some(SecretString::from(self.key_hash.clone())),
            user: Some(self.user.clone()),
            model: Some(self.model.clone()),
            model_group: self.model_group.clone(),
            session_id: self.session_id.clone(),
            start_time: Some(self.start_time.clone()),
            prompt_tokens: Some(self.prompt_tokens),
            completion_tokens: Some(self.completion_tokens),
            spend: Some(self.spend),
        };
        let metadata = serde_json::from_slice(&serde_json::to_vec(&self.metadata)?)?;
        Ok(turn_transaction(&payload, &metadata, self.saved_spend)?)
    }

    pub async fn enqueue(
        &self,
        queues: &AutorouterQueues<'_>,
        capture: Option<CapturedObservation>,
        daily: Option<DailyBaselineAttribution>,
    ) -> Result<Admission, RollupError> {
        let Some(Some(Json::Object(decision))) = &self.metadata.routing_decision else {
            return Ok(Admission::Excluded);
        };
        if decision.is_empty() {
            return Ok(Admission::Excluded);
        }
        let turn = self.transaction()?;
        // Failed requests can still invalidate a baseline. Only an unclaimed turn enters the ordinary drain.
        let outcome = self
            .account(queues, turn.as_ref(), capture, daily)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "Auto-router baseline observation was unavailable; actual turn retained");
                Admission::Retained
            });
        if outcome == Admission::Observed {
            return Ok(outcome);
        }
        let Some(actual) = turn else {
            return Ok(Admission::Excluded);
        };
        timeout(FLUSH_DEADLINE, queues.turns.push(actual)).await??;
        Ok(outcome)
    }

    async fn account(
        &self,
        queues: &AutorouterQueues<'_>,
        turn: Option<&AutoRouterTurnTransaction>,
        capture: Option<CapturedObservation>,
        daily: Option<DailyBaselineAttribution>,
    ) -> Result<Admission, RollupError> {
        let Some(evidence) = self.evidence(capture)? else {
            return Ok(Admission::Queued);
        };
        if evidence.api_key != self.key_hash
            || self.session_id.as_ref() != Some(&evidence.session_id)
        {
            return Ok(Admission::Retained);
        }
        let record = self.record(turn, evidence, daily)?;
        // Like baseline_capture::publish, count pending records only. Dropping the lease restores their order.
        let pending = queues.baseline.lease(usize::MAX).records.len();
        if pending >= BASELINE_QUEUE_LIMIT {
            tracing::warn!("Auto-router baseline observation queue is full");
            return Ok(Admission::Retained);
        }
        timeout(FLUSH_DEADLINE, queues.baseline.push(record)).await??;
        queues.logs.request_flush();
        Ok(Admission::Observed)
    }

    fn evidence(
        &self,
        capture: Option<CapturedObservation>,
    ) -> Result<Option<CapturedBaselineObservation>, RollupError> {
        match (capture, self.metadata.baseline_observation.as_deref()) {
            (None, None) => Ok(None),
            (None, Some(text)) => Ok(Some(decode_captured_baseline(text.as_bytes())?)),
            (Some(native), _) => Ok(Some(CapturedBaselineObservation {
                scope: native.scope,
                api_key: native.api_key_hash,
                session_id: native.session_id,
                router_name: native.router_name,
                baseline_model: native.baseline_model,
                model: native.model,
                prices: serde_json::from_slice(&serde_json::to_vec(&native.prices)?)?,
                observation: native.observation,
            })),
        }
    }

    fn record(
        &self,
        turn: Option<&AutoRouterTurnTransaction>,
        evidence: CapturedBaselineObservation,
        daily: Option<DailyBaselineAttribution>,
    ) -> Result<BaselineAccountingRecord, RollupError> {
        let decision: RoutingDecision =
            serde_json::from_slice(&serde_json::to_vec(&self.metadata.routing_decision)?)?;
        let costs: Option<CostBreakdown> =
            serde_json::from_slice(&serde_json::to_vec(&self.metadata.cost_breakdown)?)?;
        let pricing = baseline_cost_snapshot(&SnapshotInput {
            model: &evidence.model,
            prices: evidence.prices.as_ref(),
            actual_spend: self.spend,
            cost_breakdown: costs.as_ref(),
            routing_decision: Some(&decision),
        })?;
        let mut record = BaselineAccountingRecord {
            scope: evidence.scope,
            api_key: evidence.api_key,
            session_id: evidence.session_id,
            router_name: evidence.router_name,
            baseline_model: evidence.baseline_model,
            observation: evidence.observation,
            pricing,
            turn: turn.cloned(),
            daily,
        };
        record.observation.request_id.clone_from(&self.request_id);
        // Validate the persisted form, but keep the original Decimals up to the database bind.
        decode_baseline_record(serialize_record(&record).as_bytes())?;
        Ok(record)
    }
}

pub async fn flush<Writer>(
    queue: &UsageQueue<AutoRouterTurnTransaction>,
    drain: &AutoRouterDrain<'_, Writer>,
    shutdown: &CancellationToken,
) -> Result<(), RollupError>
where
    Writer: TurnWriter,
{
    // Once a write might have reached PostgreSQL the batch cannot safely be replayed.
    if shutdown.is_cancelled() {
        return Err(RollupError::Cancelled);
    }
    let batch = queue.drain(MAX_LOGS_PER_INTERVAL);
    drain.flush_turn_transactions(batch).await;
    Ok(())
}

pub async fn latest(
    repository: &AutoRouterSessionRepository<'_>,
    key_hash: &str,
    session_id: &str,
) -> Result<Option<AutoRouterSession>, TableError> {
    repository
        .find_latest_for_key(key_hash, &bounded_session_id(session_id))
        .await
}
