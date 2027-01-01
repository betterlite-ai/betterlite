#![cfg(test)]

use super::{PATH, routes};
use crate::{
    auth_context::testing::caller_through_key_stage,
    proxy_router::tests::router_over,
    routes::tests::{empty_config, state_for},
    routing::strategy_registration::{install_with_classifier, strategy_snapshot},
    state::ServerState,
};
use async_trait::async_trait;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_router::{
    cache_cost_routing::PreRoutingResponse,
    llm_classifier::call::{
        ClassifierCall, ClassifierCallError, ClassifierCompletion, ClassifierReply,
    },
};
use betterlite_server_inference::{
    auto_router_preview::{decision::DecisionError, route_probe},
    router_preview_validation::MAX_BYTES,
};
use betterlite_server_management::member_router_writes::{body::object, fixtures::caller};
use rstest::rstest;
use std::{
    future::{pending, ready},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tower::ServiceExt as _;

const ADMIN: &str = r#"{"user_id":"owner","user_role":"proxy_admin","api_key":"hashed-key"}"#;
const MODELS: &str = r#"[{"model_name":"small","litellm_params":{"model":"openai/gpt-4o-mini"}},{"model_name":"large","litellm_params":{"model":"openai/gpt-4o"}},{"model_name":"judge","litellm_params":{"model":"openai/gpt-4o-mini"}}]"#;

struct Judge {
    calls: AtomicUsize,
    fail: bool,
}
#[async_trait]
impl ClassifierCompletion for Judge {
    async fn complete(
        &self,
        call: &ClassifierCall,
    ) -> Result<ClassifierReply, ClassifierCallError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        assert_eq!(call.model, "judge");
        let owner = Json::Text("owner".to_owned());
        assert_eq!(call.metadata.get("user_api_key_user_id"), Some(&owner));
        if self.fail {
            return Err(ClassifierCallError::Timeout);
        }
        Ok(ClassifierReply {
            content: r#"{"tier":"COMPLEX"}"#.to_owned(),
            cost: None,
        })
    }
}

fn install(state: &ServerState) {
    let rows = serde_json::from_str(MODELS).unwrap();
    let router = router_over(&state.config, rows);
    assert!(state.shared.router.install(router));
}

async fn register(state: &Arc<ServerState>, fail: bool) -> Arc<Judge> {
    let judge = Arc::new(Judge {
        calls: AtomicUsize::new(0),
        fail,
    });
    install_with_classifier(state, Some(Arc::<Judge>::clone(&judge)))
        .await
        .unwrap();
    judge
}

async fn send(state: &Arc<ServerState>, actor: &str, config: &str) -> (u16, JsonObject) {
    let body = format!(r#"{{"prompt":"what is 2+2","complexity_router_config":{config}}}"#);
    let post = Request::post(PATH).extension(caller_through_key_stage(actor));
    let request = post.body(Body::from(body)).unwrap();
    let response = routes(state).oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), MAX_BYTES).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

const LLM: &str = r#""classifier_type":"llm","classifier_llm_config":{"model":"judge"}"#;

#[rstest]
#[case::heuristic(r#""classifier_type":"heuristic""#, false, "small", 0)]
#[case::classifier(LLM, false, "large", 1)]
#[case::fallback(LLM, true, "small", 1)]
#[tokio::test]
async fn auto_router_preview_behaviors(
    #[case] mode: &str,
    #[case] fail: bool,
    #[case] model: &str,
    #[case] calls: usize,
) {
    let state = state_for(&empty_config());
    install(&state);
    let judge = register(&state, fail).await;
    let config = format!(
        r#"{{{mode},"tiers":{{"SIMPLE":["small"],"MEDIUM":["small"],"COMPLEX":["large"],"REASONING":["large"]}}}}"#
    );
    let (status, result) = send(&state, ADMIN, &config).await;
    assert_eq!(status, 200, "{result:?}");
    assert_eq!(result["routed_model"], Json::Text(model.to_owned()));
    assert_eq!(result["routed_model_configured"], Json::Bool(true));
    let decision = object(result.get("routing_decision")).unwrap();
    if model == "large" {
        assert_eq!(decision["tier"], Json::Text("COMPLEX".to_owned()));
    }
    assert!(!decision.contains_key("savings_baseline_model"));
    assert_eq!(judge.calls.load(Ordering::Relaxed), calls);
    let live = strategy_snapshot(&state).unwrap();
    assert!(live.complexity.entries.is_empty());
}

mod visibility {
    use super::{caller, empty_config, install, rstest, state_for};
    #[rstest]
    #[case::limited(r#"{"models":["small"]}"#, &["small"])]
    #[case::all("{}", &["judge","large","small"])]
    #[tokio::test]
    async fn auto_router_preview_behaviors(#[case] actor: &str, #[case] expected: &[&str]) {
        let state = state_for(&empty_config());
        install(&state);
        let router = state.shared.router.get().unwrap();
        let key = caller(&serde_json::from_str(actor).unwrap()).unwrap();
        let mut names = state
            .available_models_for_user(router, &key, None)
            .await
            .unwrap();
        names.sort_unstable();
        assert_eq!(names, expected);
    }
}

#[tokio::test]
async fn auto_router_preview_boundaries() {
    let state = state_for(&empty_config());
    let user = r#"{"user_role":"internal_user"}"#;
    assert_eq!(send(&state, user, "{}").await.0, 403);
    let (status, missing) = send(&state, ADMIN, "{}").await;
    assert_eq!(status, 500);
    assert!(object(missing.get("detail")).unwrap().contains_key("error"));
    install(&state);
    let judge = register(&state, false).await;
    let exhausted = r#"{"user_role":"proxy_admin","api_key":"spent","max_budget":0}"#;
    let billable = format!(r#"{{{LLM},"tiers":{{"SIMPLE":"small"}}}}"#);
    let (status_denied, denied) = send(&state, exhausted, &billable).await;
    assert_eq!(status_denied, 400);
    assert!(denied.contains_key("error"));
    assert_eq!(judge.calls.load(Ordering::Relaxed), 0);
    let (bad, none) = send(&state, ADMIN, r#"{"tiers":{}}"#).await;
    assert_eq!(bad, 400);
    let expected = Json::Text(DecisionError::NoDecision.to_string());
    assert_eq!(object(none.get("detail")).unwrap()["error"], expected);
}

mod interrupted {
    use super::{
        ADMIN, DecisionError, PreRoutingResponse, caller, pending, ready, route_probe, rstest,
    };
    use futures_util::FutureExt as _;
    #[rstest]
    #[case::missing_response(false)]
    #[case::missing_decision(true)]
    fn auto_router_preview_boundaries(#[case] responded: bool) {
        let key = caller(&serde_json::from_str(ADMIN).unwrap()).unwrap();
        let mut request = route_probe(br#"{"prompt":"q","complexity_router_config":{}}"#).unwrap();
        request.prepare();
        let response = responded.then_some(PreRoutingResponse {
            model: "small".to_owned(),
            messages: None,
            routing_decision: None,
            session_affinity_ttl_seconds: None,
            litellm_params: None,
        });
        let empty = request.preview(&key, |_kwargs| ready(Ok(response)), pending());
        let missing = empty.now_or_never().unwrap().unwrap_err();
        assert!(matches!(missing, DecisionError::NoDecision));
        let failed = request.preview(&key, |_kwargs| ready(Err(DecisionError::Setup)), pending());
        let error = failed.now_or_never().unwrap().unwrap_err();
        assert!(matches!(error, DecisionError::Setup));
        let call = request.preview(&key, |_kwargs| pending(), ready(Ok(vec![])));
        assert!(call.now_or_never().is_none());
    }
}
