use std::sync::Arc;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_router::cooldown_policy::service::CooldownPolicyService;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError};
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks};
use chrono::{DateTime, Utc};

use super::fallbacks::{GenericFallbacksAdapter, Walker};
use crate::completion_ports::fallback_cooldown::LoggedFallbacks;
use crate::completion_ports::fallbacks::FallbacksAdapter;

// the routing Runtime's cooldown service and the clock its cooldown windows read
pub struct GenericCooldowns {
    pub service: Arc<CooldownPolicyService<RoutingStateStore>>,
    pub clock: fn() -> DateTime<Utc>,
}

// a run of this original_generic_function owns its walk, as the Responses stream's continuation does, and goes to these walks as it was
pub struct Handoff {
    pub call_type: &'static str,
    pub walks: Arc<dyn GenericFallbacks>,
}

// run_async_fallback cools a failed fallback target when the request's logging object logged an async failure, and the proxy's generic calls carry that object
pub struct CooledFallbacks {
    pub adapter: GenericFallbacksAdapter,
    pub cooldowns: Option<GenericCooldowns>,
    pub handoff: Option<Handoff>,
}

impl CooledFallbacks {
    pub async fn walk(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn GenericAttempt>,
        failure: Option<ErrorClass>,
    ) -> Result<GenericOutcome, GenericError> {
        let Some(cooled) = &self.cooldowns else {
            return self.adapter.walk(run, attempt, failure).await;
        };
        let logged = LoggedFallbacks {
            walk: FallbacksAdapter {
                source: Arc::clone(&self.adapter.source),
                config: Arc::clone(&self.adapter.config),
            },
            service: Arc::clone(&cooled.service),
            clock: cooled.clock,
        };
        let walker = Walker::Logged(&logged);
        self.adapter
            .walk_through(run, attempt, failure, &walker)
            .await
    }
}

#[async_trait]
impl GenericFallbacks for CooledFallbacks {
    fn update(
        &self,
        model: &str,
        request: &mut RequestMap,
        metadata_key: &str,
    ) -> Result<(), RouterError> {
        self.adapter.update(model, request, metadata_key)
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError> {
        if let Some(handoff) = &self.handoff
            && matches!(
                run.request.get("original_generic_function"),
                Some(Json::Text(name)) if name == handoff.call_type
            )
        {
            return handoff.walks.run(run, attempt).await;
        }
        self.walk(run, attempt, None).await
    }
}
