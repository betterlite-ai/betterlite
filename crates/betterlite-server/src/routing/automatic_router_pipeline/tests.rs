#![cfg(test)]

mod cache_host;
mod context;

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_router::adaptive_classification::config::AdaptiveRouterWeights;
use betterlite_router::adaptive_feedback::FeedbackCounters;
use betterlite_router::adaptive_persistence::service::QueueSize;
use betterlite_router::adaptive_selection::StateSnapshot;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_ops::root_routes::{
    ADAPTIVE_ROUTER_STATE_PATH, AdaptiveRouterSnapshots, FRESH_ROUTER, RootRouteState, RouterLive,
    adaptive_router_routes,
};
use serde::Deserialize;
use tower::ServiceExt as _;

// alpha has seen traffic, with a distinct value in each counter; beta is fresh
const OBSERVED: RouterLive = RouterLive {
    feedback: FeedbackCounters {
        attributed: 2,
        without_context: 3,
        cross_model: 4,
        response_updates: 5,
    },
    feedback_contexts_live: 1,
    queue: QueueSize {
        state_pending: 6,
        session_pending: 7,
        max_state_seen: 8,
        max_session_seen: 9,
    },
};

struct TwoRouters;

#[async_trait]
impl AdaptiveRouterSnapshots for TwoRouters {
    fn snapshots(&self) -> Vec<Vec<StateSnapshot>> {
        let snapshot = |router_name: &str| StateSnapshot {
            router_name: router_name.to_owned(),
            available_models: vec!["fast".to_owned()],
            weights: AdaptiveRouterWeights {
                quality: 0.5_f64,
                economy: 0.5_f64,
            },
            model_costs: Vec::new(),
            cells: Vec::new(),
        };
        vec![vec![snapshot("alpha")], vec![snapshot("beta")]]
    }

    async fn observed(&self) -> Vec<Vec<(StateSnapshot, RouterLive)>> {
        self.snapshots()
            .into_iter()
            .zip([OBSERVED, FRESH_ROUTER])
            .map(|(entries, live)| entries.into_iter().map(|row| (row, live)).collect())
            .collect()
    }
}

#[derive(Deserialize)]
struct RoutersReply {
    routers: Vec<LiveReply>,
}

#[derive(Deserialize)]
struct LiveReply {
    router_name: String,
    feedback_contexts_live: u64,
    feedback_attributed_total: u64,
    feedback_without_context_total: u64,
    cross_model_feedback_total: u64,
    response_signal_updates_total: u64,
    queue: QueueReply,
}

#[derive(Deserialize)]
struct QueueReply {
    state_pending: u64,
    session_pending: u64,
    max_state_seen: u64,
    max_session_seen: u64,
}

impl LiveReply {
    // the router's name and its nine counters in wire order, read by destructuring so no field goes unread
    fn counters(self) -> (String, [u64; 9]) {
        let Self {
            router_name,
            feedback_contexts_live,
            feedback_attributed_total,
            feedback_without_context_total,
            cross_model_feedback_total,
            response_signal_updates_total,
            queue,
        } = self;
        let QueueReply {
            state_pending,
            session_pending,
            max_state_seen,
            max_session_seen,
        } = queue;
        let counters = [
            feedback_contexts_live,
            feedback_attributed_total,
            feedback_without_context_total,
            cross_model_feedback_total,
            response_signal_updates_total,
            state_pending,
            session_pending,
            max_state_seen,
            max_session_seen,
        ];
        (router_name, counters)
    }
}

// get_state_snapshot reads each router's own post-call counters and queue into its six live fields
#[tokio::test]
async fn automatic_router_pipeline_behaviors() {
    let mut request = Request::builder()
        .method("GET")
        .uri(ADAPTIVE_ROUTER_STATE_PATH)
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(master_caller());
    let state = RootRouteState {
        adaptive_routers: Arc::new(TwoRouters),
    };
    let response = adaptive_router_routes(state)
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let reply: RoutersReply = serde_json::from_slice(&body).unwrap();
    let observed: Vec<(String, [u64; 9])> =
        reply.routers.into_iter().map(LiveReply::counters).collect();
    assert_eq!(
        observed,
        vec![
            (
                "alpha".to_owned(),
                [
                    1_u64, 2_u64, 3_u64, 4_u64, 5_u64, 6_u64, 7_u64, 8_u64, 9_u64
                ]
            ),
            ("beta".to_owned(), [0_u64; 9]),
        ]
    );
}

use crate::proxy_router::tests::router_over;
use crate::routes::tests::{empty_config, state_for};
use crate::routing::strategy_registration::start;
use crate::state::ServerState;

async fn installed(models: &str) -> Arc<ServerState> {
    let state = state_for(&empty_config());
    let entries = serde_json::from_str(models).unwrap();
    let router = router_over(&state.config, entries);
    assert!(state.shared.router.install(router));
    start(&state).await.unwrap();
    state
}

const ADAPTIVE: &str = r#"[
      {"model_name":"fast","litellm_params":{"model":"openai/gpt-4o-mini"}},
      {"model_name":"smart","litellm_params":{"model":"auto_router/adaptive_router","tags":["red"],"adaptive_router_config":{"available_models":["fast"]}}},
      {"model_name":"smart","litellm_params":{"model":"auto_router/adaptive_router","tags":["blue"],"adaptive_router_config":{"available_models":["fast"]}}}
    ]"#;

#[tokio::test]
async fn tagged_feedback_is_isolated_and_expires() {
    use betterlite_router::adaptive_feedback::observation::CallObservation;
    use betterlite_router::strategy_registration::registry::StrategyKey;

    let state = installed(ADAPTIVE).await;
    let live = state.shared.strategies.get().unwrap();
    let registry = live.registration.published.load_full();
    let tagged = &registry.adaptive.entries["smart"];
    let key = StrategyKey {
        model_name: "smart".to_owned(),
        tags: vec!["blue".to_owned()],
    };
    let blue = live.observations(&key, &tagged[1].strategy).unwrap();
    assert!(live.observations(&key, &tagged[0].strategy).is_none());
    let observation = CallObservation {
        litellm_params: Some(serde_json::from_str(r#"{"litellm_session_id":"turn","metadata":{"adaptive_router_chosen_model":"fast"}}"#).unwrap()),
        messages: Vec::new(),
        response: None,
        response_status: Some(500),
        exception_status: None,
    };
    blue.feedback
        .lock()
        .unwrap()
        .record(&observation, 500, 0)
        .unwrap();
    let fresh = live.observed(1).await;
    assert_eq!(fresh[0][0].1, FRESH_ROUTER);
    assert_eq!(fresh[0][1].1.feedback_contexts_live, 1);
    assert_eq!(
        live.observed(u64::MAX).await[0][1].1.feedback_contexts_live,
        0
    );
}
