use std::convert::Infallible;
use std::sync::Arc;

use betterlite_auth::reservation_settlement::error::SettlementError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_config::collector::TracebackPolicy;
use betterlite_core::cost::batch_status::batch_cost_is_final;
use betterlite_db::spend_attribution::access_groups::ServedDeployments;
use betterlite_logging::end_user::{
    CostTrackingService,
    EndUserIdError,
    get_end_user_id_for_cost_tracking as end_user_for_cost_tracking, // ast-grep-ignore: no-long-names
};
use betterlite_logging::langfuse_projections::steering::truthiness;
use betterlite_logging::spend_metadata::{SpendMetadataError, merged_spend_metadata};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_fields::decimal_lexeme::DecimalLexemeError;
use rust_decimal::Decimal;
use tokio::sync::watch;
use tokio_util::task::TaskTracker;

use super::event::SuccessCall;
use super::facts::Facts;
use super::failure::{missing_cost, report};
use super::json::{object_of, tag_slice, text_of};
use super::ports::{
    CallbackAlerts, CallbackCounters, CallbackSettings, CallbackSpendWrite, SpendCacheUpdates,
};
use super::reservation::{handle_from_metadata, release_reservation};
use super::settle::{Settlement, settle};
use crate::alerting::budget_alerts::CustomerSpend;
use crate::spend::estimates::ports::Clock;
use crate::spend::failure::enrich::{FailureIdentityLookup, enrich_failure_metadata};
use crate::spend::failure::fields::{
    TrackingIdentity, should_track_cost_callback, write_spend_metadata_to_kwargs,
};
use crate::spend::settlement::error::SpendSettlementError;
use crate::spend::settlement::ports::{CounterBatchScope, ReservationSettlement};
use crate::spend_cache_update::UpdateInput;
use crate::spend_cache_update::cache::SpendCache;

const CAPTURED_IDENTITY_CALL_TYPES: [&str; 2] = ["aretrieve_batch", "CallTypes.aretrieve_batch"];

pub struct CostTracker {
    pub settings: CallbackSettings,
    pub reservations: Arc<dyn ReservationSettlement>,
    pub batch: Arc<dyn CounterBatchScope>,
    pub cache: Arc<dyn SpendCache>,
    pub counters: Arc<dyn CallbackCounters>,
    pub write: Arc<dyn CallbackSpendWrite>,
    pub updates: Option<Arc<dyn SpendCacheUpdates>>,
    pub alerts: Arc<dyn CallbackAlerts>,
    pub identity: Option<Arc<dyn FailureIdentityLookup>>,
    pub deployments: Option<Arc<dyn ServedDeployments>>,
    pub clock: Arc<dyn Clock>,
    pub tracebacks: watch::Receiver<TracebackPolicy>,
    pub tasks: TaskTracker,
}

#[derive(Debug, thiserror::Error)]
pub enum TrackError {
    #[error(transparent)]
    Metadata(#[from] SpendMetadataError),
    #[error(transparent)]
    EndUser(#[from] EndUserIdError),
    #[error(transparent)]
    Release(#[from] SettlementError),
    #[error(transparent)]
    Settle(#[from] SpendSettlementError<Infallible>),
    #[error("the {field} field must have the declared type")]
    FieldType { field: &'static str },
    #[error("the request cost is not a number")]
    Cost(#[source] DecimalLexemeError),
    #[error("the {field} value could not be rebuilt as JSON")]
    Json {
        field: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error(
        "Cost tracking failed for model={model}.\nDebug info - {debug}\nAdd custom pricing - https://docs.litellm.ai/docs/proxy/custom_pricing"
    )]
    Tracking { model: String, debug: String },
}

// _PROXY_track_cost_callback: every branch reports through the outer catch and never reaches the inference path
pub async fn track_success(tracker: &CostTracker, call: SuccessCall) {
    let Err(failure) = attempt(tracker, &call).await else {
        return;
    };
    report(tracker, &call.kwargs, &failure);
}

async fn attempt(tracker: &CostTracker, call: &SuccessCall) -> Result<(), TrackError> {
    let mut kwargs = call.kwargs.clone();
    let litellm_params = object_of(kwargs.get("litellm_params"))
        .cloned()
        .unwrap_or_default();
    let end_user_id = end_user_for_cost_tracking(
        &litellm_params,
        CostTrackingService::LitellmLogging,
        &tracker.settings.end_user,
    )?;
    let mut metadata = merged_spend_metadata(&litellm_params)?;
    let call_type = text_of(kwargs.get("call_type")).map(ToOwned::to_owned);
    enrich_identity(tracker, &mut kwargs, &mut metadata, call_type.as_deref()).await;
    let reservation = handle_from_metadata(&metadata);
    if deferred_batch_release(tracker, call, call_type.as_deref(), reservation.as_ref()).await? {
        return Ok(());
    }
    let facts = Facts::read(&kwargs, &metadata, end_user_id.as_deref(), tracker)?;
    let context = Context {
        tracker,
        call,
        kwargs: &kwargs,
        reservation: reservation.as_ref(),
        call_type: call_type.as_deref(),
    };
    match facts.response_cost {
        Some(_cost) => charge(&context, &facts).await,
        None => missing_cost(&context, &facts).await,
    }
}

pub struct Context<'run, 'call> {
    pub tracker: &'run CostTracker,
    pub call: &'call SuccessCall,
    pub kwargs: &'call JsonObject,
    pub reservation: Option<&'call ReservationHandle>,
    pub call_type: Option<&'call str>,
}

async fn enrich_identity(
    tracker: &CostTracker,
    kwargs: &mut JsonObject,
    metadata: &mut JsonObject,
    call_type: Option<&str>,
) {
    let key_present = metadata.get("user_api_key").is_some_and(truthiness);
    let user_missing = metadata
        .get("user_api_key_user_id")
        .is_none_or(|value| !truthiness(value));
    if !key_present || !user_missing {
        return;
    }
    let resolve = call_type.is_none_or(|name| !CAPTURED_IDENTITY_CALL_TYPES.contains(&name));
    enrich_failure_metadata(metadata, tracker.identity.as_deref(), resolve).await;
    write_spend_metadata_to_kwargs(kwargs, metadata);
}

async fn deferred_batch_release(
    tracker: &CostTracker,
    call: &SuccessCall,
    call_type: Option<&str>,
    reservation: Option<&ReservationHandle>,
) -> Result<bool, TrackError> {
    let Some(batch) = call.response.batch_status() else {
        return Ok(false);
    };
    if call_type != Some("aretrieve_batch") || batch_cost_is_final(batch) {
        return Ok(false);
    }
    release_reservation(tracker.reservations.as_ref(), reservation).await?;
    Ok(true)
}

async fn charge(context: &Context<'_, '_>, facts: &Facts<'_>) -> Result<(), TrackError> {
    if !should_track(context, facts) {
        return release_reservation(context.tracker.reservations.as_ref(), context.reservation)
            .await
            .map_err(TrackError::from);
    }
    let cost = facts.response_cost.unwrap_or(Decimal::ZERO);
    if !settle(context.tracker, settlement(context, facts, cost)).await? {
        return Ok(());
    }
    submit_cache_update(context.tracker, facts, cost);
    let spend = CustomerSpend {
        token: facts.token,
        key_alias: facts.key_alias,
        end_user_id: facts.end_user_id,
        response_cost: Some(cost),
        max_budget: facts.end_user_max_budget,
    };
    context.tracker.alerts.customer_spend(spend).await;
    Ok(())
}

fn should_track(context: &Context<'_, '_>, facts: &Facts<'_>) -> bool {
    let identity = TrackingIdentity {
        hashed_user_api_key: facts.token,
        user_id: facts.user_id,
        team_id: facts.team_id,
        end_user_id: facts.end_user_id,
        agent_id: facts.agent_id,
    };
    should_track_cost_callback(
        context.tracker.settings.spend_updates,
        &identity,
        context.call_type,
    )
}

fn settlement<'call, 'spend>(
    context: &'spend Context<'_, 'call>,
    facts: &'spend Facts<'_>,
    cost: Decimal,
) -> Settlement<'call, 'spend>
where
    'call: 'spend,
{
    Settlement {
        call: context.call,
        kwargs: context.kwargs,
        response: facts.sl_object,
        response_cost: cost,
        token: facts.token,
        user_id: facts.user_id,
        team_id: facts.team_id,
        org_id: facts.org_id,
        project_id: facts.project_id,
        end_user_id: facts.end_user_id,
        reservation: context.reservation,
        tags: facts.tags.as_ref(),
        groups: &facts.groups,
    }
}

fn submit_cache_update(tracker: &CostTracker, facts: &Facts<'_>, cost: Decimal) {
    let Some(updates) = &tracker.updates else {
        return;
    };
    updates.submit(UpdateInput {
        token: facts.token.map(ToOwned::to_owned),
        user_id: facts.user_id.map(ToOwned::to_owned),
        end_user_id: facts.end_user_id.map(ToOwned::to_owned),
        team_id: facts.team_id.map(ToOwned::to_owned),
        response_cost: Some(cost),
        span: None,
        tags: tag_slice(facts.tags.as_ref()).map(<[Json]>::to_vec),
    });
}
