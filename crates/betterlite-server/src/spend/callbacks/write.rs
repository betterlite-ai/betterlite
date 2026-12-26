use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::collector::TracebackPolicy;
use betterlite_db::daily_records::projection::DailyPricing;
use betterlite_db::request_usage::TurnEnvironment;
use betterlite_db::spend_queues::entity::SpendAmount;
use betterlite_db::spend_writer::request::{PayloadFuture, SpendPayloadSource, SpendUpdateRequest};
use betterlite_logging::payload::deps::PayloadClock;
use betterlite_models::decisions::Json;
use chrono::Utc;
use tokio::sync::watch;

use super::ports::{CallbackSpend, CallbackSpendWrite};
use crate::spend::failure::fields::completion_start;
use crate::spend::payload::{
    PayloadRequest, SpendCache, SpendPayloadError, SpendPayloadSettings, SpendResponse,
    get_logging_payload,
};
use crate::spend::runtime::SpendRuntime;
use crate::spend::runtime::pricing::{PricingView, RouteEndpoints};

// db_spend_update_writer.update_database over the one runtime's queues and log attachment
pub struct RuntimeCallbackSpendWrite {
    pub runtime: Arc<SpendRuntime>,
    pub settings: SpendPayloadSettings,
    pub cache: Option<Arc<dyn SpendCache + Send + Sync>>,
    pub clock: Arc<dyn PayloadClock>,
    pub session_uuid: String,
}

#[async_trait]
impl CallbackSpendWrite for RuntimeCallbackSpendWrite {
    async fn write(&self, spend: &CallbackSpend<'_>) -> bool {
        let writer = self.runtime.writer();
        let payloads = SuccessPayloads {
            spend,
            settings: self.settings,
            cache: self.cache.as_deref(),
            clock: self.clock.as_ref(),
            session_uuid: &self.session_uuid,
            // the runtime's receiver, so the success payload follows the policy every environment write sends
            tracebacks: &self.runtime.tracebacks,
        };
        let view = PricingView(self.runtime.pricing.as_ref());
        let pricing = DailyPricing {
            context: &view,
            zone: self.runtime.pricing.zone(),
            fallback_moment: Utc::now(),
        };
        let turns = TurnEnvironment {
            pricing: &pricing,
            endpoints: &RouteEndpoints,
        };
        let update = SpendUpdateRequest::<PricingView<'_>> {
            response_cost: Some(SpendAmount(spend.response_cost)),
            token: spend.token,
            user_id: spend.user_id,
            end_user_id: spend.end_user_id,
            team_id: spend.team_id,
            org_id: spend.org_id,
            project_id: spend.project_id,
            kwargs: Some(spend.kwargs),
            response_names: spend.response_names,
            realtime_names: spend.realtime_names,
            model_access_groups: &[],
            turn_environment: Some(&turns),
        };
        writer.update_database(&payloads, &update).await
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CallbackWriteError {
    #[error(transparent)]
    Payload(#[from] SpendPayloadError),
    #[error("the success spend log could not be written as JSON")]
    Encode {
        #[source]
        source: serde_json::Error,
    },
}

struct SuccessPayloads<'spend> {
    spend: &'spend CallbackSpend<'spend>,
    settings: SpendPayloadSettings,
    cache: Option<&'spend (dyn SpendCache + Send + Sync)>,
    clock: &'spend dyn PayloadClock,
    session_uuid: &'spend str,
    tracebacks: &'spend watch::Receiver<TracebackPolicy>,
}

impl SpendPayloadSource for SuccessPayloads<'_> {
    type Error = CallbackWriteError;

    fn build(&self) -> PayloadFuture<'_, Self::Error> {
        Box::pin(async move {
            let response = match self.spend.response {
                Some(Json::Object(body)) => SpendResponse::Mapping(body),
                Some(
                    Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_),
                ) => SpendResponse::Other,
                None => SpendResponse::Absent,
            };
            let cache = self.cache.map(|shared| -> &dyn SpendCache { shared });
            let request = PayloadRequest {
                kwargs: self.spend.kwargs,
                response,
                start_time: self.spend.start_time,
                end_time: self.spend.end_time,
                completion_start_time: completion_start(self.spend.kwargs),
                router: None,
                cache,
                clock: self.clock,
                session_uuid: self.session_uuid,
                tracebacks: self.tracebacks,
            };
            let payload = get_logging_payload(&request, &self.settings, &Utc)?;
            serde_json::to_vec(&payload).map_err(|source| CallbackWriteError::Encode { source })
        })
    }
}
