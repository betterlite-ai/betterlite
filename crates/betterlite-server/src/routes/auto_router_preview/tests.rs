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
use betterlite_router::llm_classifier::call::{
    ClassifierCall, ClassifierCallError, ClassifierCompletion, ClassifierReply,
};
use betterlite_server_inference::{
    auto_router_preview::decision::DecisionError, router_preview_validation::MAX_BYTES,
};
use betterlite_server_management::member_router_writes::body::object;
use futures_util::future::{Either, select};
use rstest::rstest;
use std::future::pending;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;

const ADMIN: &str = r#"{"user_id":"owner","user_role":"proxy_admin","api_key":"hashed-key"}"#;
const MODELS: &str = r#"[{"model_name":"small","litellm_params":{"model":"openai/gpt-4o-mini"}},{"model_name":"large","litellm_params":{"model":"openai/gpt-4o"}},{"model_name":"judge","litellm_params":{"model":"openai/gpt-4o-mini"}}]"#;

struct Judge {
    calls: AtomicUsize,
    fail: bool,
    stall: AtomicBool,
    started: Notify,
    dropped: CancellationToken,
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
        let hash = Json::Text("hashed-key".to_owned());
        assert_eq!(call.metadata.get("user_api_key_hash"), Some(&hash));
        if self.stall.load(Ordering::Relaxed) {
            let _guard = self.dropped.clone().drop_guard();
            self.started.notify_one();
            pending::<()>().await;
        }
        if self.fail {
            return Err(ClassifierCallError::Timeout);
        }
        Ok(ClassifierReply {
            content: r#"{"tier":"COMPLEX"}"#.to_owned(),
            cost: None,
        })
    }
}

async fn register(state: &Arc<ServerState>, fail: bool) -> Arc<Judge> {
    let rows = serde_json::from_str(MODELS).unwrap();
    let router = router_over(&state.config, rows);
    assert!(state.shared.router.install(router));
    let judge = Arc::new(Judge {
        calls: AtomicUsize::new(0),
        fail,
        stall: AtomicBool::new(false),
        started: Notify::new(),
        dropped: CancellationToken::new(),
    });
    let install = install_with_classifier(state, Some(Arc::<Judge>::clone(&judge)));
    install.await.unwrap();
    judge
}

async fn send(state: &Arc<ServerState>, actor: &str, config: &str) -> (u16, JsonObject) {
    let body = format!(
        r#"{{"messages":[{{"role":"other","content":[{{}}]}},{{"role":"user","content":[{{}},{{"type":"text","text":"what is 2+2"}}]}}],"complexity_router_config":{config}}}"#
    );
    let post = Request::post(PATH).extension(caller_through_key_stage(actor));
    let request = post.body(Body::from(body)).unwrap();
    let response = routes(state).oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), MAX_BYTES).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

const LLM: &str = r#""classifier_type":"llm","classifier_llm_config":{"model":"judge"}"#;

const LOCAL: &str = r#""classifier_type":"heuristic""#;
const LIMITED: &str = r#"{"user_role":"proxy_admin","models":["large"]}"#;
#[rstest]
#[case::heuristic(LOCAL, false, "small", 0, ADMIN)]
#[case::limited(LOCAL, false, "small", 0, LIMITED)]
#[case::classifier(LLM, false, "large", 1, ADMIN)]
#[case::throttled(LLM, false, "large", 1, r#"{"user_id":"owner","user_role":"proxy_admin","api_key":"hashed-key","max_budget":0,"rpm_limit":30,"metadata":{"throttle_on_budget_exceeded":true}}"#)]
#[case::fallback(LLM, true, "small", 1, ADMIN)]
#[tokio::test]
async fn auto_router_preview_behaviors(
    #[case] mode: &str,
    #[case] fail: bool,
    #[case] model: &str,
    #[case] calls: usize,
    #[case] actor: &str,
) {
    let state = state_for(&empty_config());
    let throttle = serde_json::from_str("0.5").unwrap();
    let overrides = &state.auth_key_validation.overrides;
    overrides.set("budget_exceeded_throttle_percentage", throttle);
    let judge = register(&state, fail).await;
    let config = format!(
        r#"{{{mode},"tiers":{{"SIMPLE":["small"],"MEDIUM":["small"],"COMPLEX":["large"],"REASONING":["large"]}}}}"#
    );
    let (status, result) = send(&state, actor, &config).await;
    assert_eq!(status, 200, "{result:?}");
    assert_eq!(result["routed_model"], Json::Text(model.to_owned()));
    let visible = Json::Bool(actor != LIMITED);
    assert_eq!(result["routed_model_configured"], visible);
    let decision = object(result.get("routing_decision")).unwrap();
    if model == "large" {
        assert_eq!(decision["tier"], Json::Text("COMPLEX".to_owned()));
    }
    assert!(!decision.contains_key("savings_baseline_model"));
    assert_eq!(judge.calls.load(Ordering::Relaxed), calls);
    let live = strategy_snapshot(&state).unwrap();
    assert!(live.complexity.entries.is_empty());
}

#[tokio::test]
async fn auto_router_preview_boundaries() {
    let state = state_for(&empty_config());
    let (empty_id, detail) = send(&state, ADMIN, r#"{},"saved_model_id":"""#).await;
    assert_eq!(empty_id, 422);
    let issue: Json = serde_json::from_str(r#"[{"type":"string_too_short","loc":["body","saved_model_id"],"msg":"String should have at least 1 character"}]"#).unwrap();
    assert_eq!(detail["detail"], issue);
    let user = r#"{"user_role":"internal_user"}"#;
    assert_eq!(send(&state, user, "{}").await.0, 403);
    let inline = r#"{"classifier_type":"llm"}"#;
    let saved = format!(r#"{inline},"saved_model_id":"missing""#);
    let (invalid, detail_body) = send(&state, user, inline).await;
    assert_eq!(invalid, 422);
    let expected_issue: Json = serde_json::from_str(r#"[{"type":"value_error","loc":["body","complexity_router_config"],"msg":"Invalid classifier settings"}]"#).unwrap();
    assert_eq!(detail_body["detail"], expected_issue);
    assert_eq!(send(&state, user, &saved).await, (invalid, detail_body));
    let (status, missing) = send(&state, ADMIN, "{}").await;
    assert_eq!(status, 500);
    assert!(object(missing.get("detail")).unwrap().contains_key("error"));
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
    use super::{ADMIN, Either, LLM, Ordering, empty_config, register, select, send, state_for};
    #[tokio::test]
    async fn auto_router_preview_boundaries() {
        let state = state_for(&empty_config());
        let judge = register(&state, false).await;
        judge.stall.store(true, Ordering::Relaxed);
        let config = format!(r#"{{{LLM},"tiers":{{"SIMPLE":"small"}}}}"#);
        let request = Box::pin(send(&state, ADMIN, &config));
        let started = Box::pin(judge.started.notified());
        let result = select(request, started).await;
        assert!(matches!(result, Either::Right(_)));
        drop(result);
        assert!(judge.dropped.is_cancelled());
        assert_eq!(judge.calls.load(Ordering::Relaxed), 1);
    }
}
