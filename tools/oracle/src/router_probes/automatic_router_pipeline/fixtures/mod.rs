use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use super::{Mode, OperationError, Script, invalid};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server::routing::strategy_registration::install_with_classifier;
use betterlite_server::server::chat_setup::chat_executor;
use betterlite_server::server::inputs::StartupOutputs;
use betterlite_server::server::shared_state::shared_from_startup;
use betterlite_server::state::ServerState;
use betterlite_server_management::model_reload::cache::ReconcileOutcome;
use betterlite_server_ops::deployment_sync_port::bounded_reload;
use rand::{SeedableRng as _, rngs::StdRng};
use serde_json::json;
use std::future::pending;
use std::sync::{Mutex, PoisonError};
use tokio::runtime::Builder;
use tokio::sync::Barrier;
use tokio::time::sleep;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_router::classifier_verdict::response_format::TierClassificationFormat;
use betterlite_router::llm_classifier::call::{
    ClassifierCall, ClassifierCallError, ClassifierCompletion, ClassifierReply,
};
use betterlite_router::router_predicates::JsonMap;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize)]
pub(super) struct Recorded {
    model: String,
    messages: Vec<ChatMessage>,
    response_format: TierClassificationFormat,
    timeout: f64,
    metadata: JsonMap,
    proxy_server_request: Json,
    turn_off_message_logging: Option<bool>,
    session: JsonMap,
}

pub(super) struct Provider {
    pub(super) sent: Mutex<Vec<Recorded>>,
    pub(super) cancel: Option<CancellationToken>,
    barrier: Option<Barrier>,
}

#[async_trait]
impl ClassifierCompletion for Provider {
    async fn complete(
        &self,
        call: &ClassifierCall,
    ) -> Result<ClassifierReply, ClassifierCallError> {
        let number = {
            let mut sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
            sent.push(Recorded {
                model: call.model.clone(),
                messages: call.messages.clone(),
                response_format: call.response_format.clone(),
                timeout: call.timeout.as_secs_f64(),
                metadata: call.metadata.clone(),
                proxy_server_request: call.proxy_server_request.clone(),
                turn_off_message_logging: call.turn_off_message_logging,
                session: call.session.clone(),
            });
            sent.len()
        };
        if let Some(barrier) = self.barrier.as_ref().filter(|_| number <= 2) {
            timeout(Duration::from_secs(5), barrier.wait())
                .await
                .map_err(|_elapsed| ClassifierCallError::Timeout)?;
        }
        if let Some(token) = self.cancel.as_ref().filter(|_| number == 1) {
            token.cancel();
            return pending().await;
        }
        Ok(ClassifierReply {
            content: r#"{"tier":"SIMPLE"}"#.to_owned(),
            cost: None,
        })
    }
}

pub(super) struct Fixture {
    pub(super) provider: Arc<Provider>,
    pub(super) state: Arc<ServerState>,
    pub(super) caller: Option<UserAPIKeyAuth>,
}

pub(super) async fn fixture(script: &Script) -> Result<Fixture, OperationError> {
    let provider = Arc::new(Provider {
        sent: Mutex::new(Vec::new()),
        cancel: (script.mode == Mode::CancelFirst).then(CancellationToken::new),
        barrier: (script.mode == Mode::Concurrent).then(|| Barrier::new(2)),
    });
    let caller = script
        .caller_hash
        .as_ref()
        .map(|hash| {
            let fields = BTreeMap::from([("api_key".to_owned(), JsonData::String(hash.clone()))]);
            UserAPIKeyAuth::construct(AuthInput::Dict(fields))
        })
        .transpose()
        .map_err(invalid)?;
    let state = setup(&script.model_list, Arc::clone(&provider)).await?;
    Ok(Fixture {
        provider,
        state,
        caller,
    })
}

async fn setup(
    models: &[Json],
    provider: Arc<Provider>,
) -> Result<Arc<ServerState>, OperationError> {
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    let document = json!({"model_list":models}).to_string();
    let config = loader.load(&document).map_err(invalid)?;
    let executor =
        chat_executor(&config, &loader.lookup, StdRng::seed_from_u64(1)).map_err(invalid)?;
    let startup = StartupOutputs::in_memory(&executor.model_cost).map_err(invalid)?;
    let shared = shared_from_startup(&config, &executor, startup, &TaskTracker::new(), false)
        .await
        .map_err(invalid)?;
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    parts.entries = transcode(models).map_err(invalid)?;
    let router = ProxyRouter::build(parts).map_err(invalid)?;
    if !shared.router.install(router) {
        return Err(invalid("the in-memory router is already installed"));
    }
    let state = Arc::new(ServerState::new(&config, Arc::new(executor), shared));
    install_with_classifier(&state, Some(provider))
        .await
        .map_err(invalid)?
        .load_persisted()
        .await
        .map_err(invalid)?;
    Ok(state)
}

use betterlite_router::complexity_placement_gates::eligibility::{
    EligibilityError, EligibilityProbe, GroupEligibility,
};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::completion_ports::routing::eligibility::{
    DeploymentHealth, deployments_for_request,
};
use betterlite_sdk::router_completion::types::RouterError;

#[async_trait]
impl GroupEligibility for Provider {
    async fn can_serve(&self, _probe: EligibilityProbe<'_>) -> Result<bool, EligibilityError> {
        Ok(true)
    }
}

#[async_trait]
impl DeploymentHealth for Provider {
    async fn healthy_for(
        &self,
        router: &ProxyRouter,
        caller: &UserAPIKeyAuth,
        probe: EligibilityProbe<'_>,
    ) -> Result<Vec<DeploymentSpec>, RouterError> {
        deployments_for_request(router, probe.model_group, caller)
            .map_err(|error| RouterError::from(error.to_string()))
    }
}

pub(super) fn reload_completed(delay_ms: u32) -> Result<bool, OperationError> {
    let runtime = Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .map_err(invalid)?;
    let result = runtime.block_on(bounded_reload(async {
        sleep(Duration::from_millis(u64::from(delay_ms))).await;
        ReconcileOutcome {
            still_desired: None,
            live_after: Some(BTreeSet::new()),
        }
    }));
    Ok(result.live_after.is_some())
}
