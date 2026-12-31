mod error;
mod wire;

mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::Router;
use axum::extract::{Extension, State};
use axum::routing::get;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_router::adaptive_feedback::FeedbackCounters;
use betterlite_router::adaptive_persistence::service::QueueSize;
use betterlite_router::adaptive_selection::StateSnapshot;

use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::management_guards::caller::caller_has_admin_view;

use self::error::RootRouteError;
use self::wire::{BanditWire, LiveWire, RoutersBody, SnapshotWire};

pub const HOME_PATH: &str = "/";
pub const ADAPTIVE_ROUTER_STATE_PATH: &str = "/adaptive_router/state";

// LiteLLM's llm_router.adaptive_routers: the deployments under each router key, in the registry's own order; an empty outer list is both "no router" and "no adaptive routers"
#[async_trait]
pub trait AdaptiveRouterSnapshots: Send + Sync {
    fn snapshots(&self) -> Vec<Vec<StateSnapshot>>;

    async fn observed(&self) -> Vec<Vec<(StateSnapshot, RouterLive)>> {
        self.snapshots()
            .into_iter()
            .map(|entries| entries.into_iter().map(|row| (row, FRESH_ROUTER)).collect())
            .collect()
    }
}

// a router nothing has observed yet: LiteLLM's counters start at zero and its update queue is empty
pub const FRESH_ROUTER: RouterLive = RouterLive {
    feedback: FeedbackCounters {
        attributed: 0,
        without_context: 0,
        cross_model: 0,
        response_updates: 0,
    },
    feedback_contexts_live: 0,
    queue: QueueSize {
        state_pending: 0,
        session_pending: 0,
        max_state_seen: 0,
        max_session_seen: 0,
    },
};

// get_state_snapshot's post-call hook counters and update queue, read beside the bandit state
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouterLive {
    pub feedback: FeedbackCounters,
    pub feedback_contexts_live: usize,
    pub queue: QueueSize,
}

#[derive(Clone)]
pub struct RootRouteState {
    // read per request, so a router the database sync installs later answers too
    pub adaptive_routers: Arc<dyn AdaptiveRouterSnapshots>,
}

pub fn home_routes() -> Router {
    // the gateway mounts home only while no docs route takes "/", since Starlette answers the first match
    Router::new().route(HOME_PATH, get(|| async { Json("LiteLLM: RUNNING") }))
}

pub fn adaptive_router_routes(state: RootRouteState) -> Router {
    Router::new()
        .route(
            ADAPTIVE_ROUTER_STATE_PATH,
            get(
                |State(root_state): State<RootRouteState>,
                 caller: Option<Extension<AuthContext>>| async move {
                    adaptive_router_state(
                        &root_state,
                        caller.as_ref().map(|extension| &extension.0.principal),
                    )
                    .await
                },
            ),
        )
        .with_state(state)
}

async fn adaptive_router_state(
    state: &RootRouteState,
    principal: Option<&Principal>,
) -> Result<Json<RoutersBody>, RootRouteError> {
    if !principal.is_some_and(caller_has_admin_view) {
        return Err(RootRouteError::AdminViewRequired);
    }
    let snapshots = state.adaptive_routers.observed().await;
    if snapshots.is_empty() {
        return Err(RootRouteError::NoAdaptiveRouter);
    }
    let mut routers = Vec::new();
    for (snapshot, live) in snapshots.into_iter().flatten() {
        routers.push(SnapshotWire {
            bandit: BanditWire::from(snapshot),
            live: LiveWire::from(live),
        });
    }
    Ok(Json(RoutersBody { routers }))
}
