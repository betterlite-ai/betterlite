use std::future::ready;
use std::sync::Arc;

use axum::http::StatusCode;
use tokio::net::TcpListener;

use super::super::routes;
use super::{
    answer, body_text, call_id, config, error_details, exchange, header_text, installed,
    record_requests, request,
};
use crate::routes::tests::state_for;
use crate::state::ServerState;

const GUARD_BODY: &str = r#"{"model":"guard","input":"hello"}"#;

// one guard deployment under a known id, with the model_info and router_settings the case adds
fn guard_state(base: &str, info: &str, settings: &str) -> Arc<ServerState> {
    let source = format!(
        "{settings}model_list:\n  - model_name: guard\n    litellm_params: {{model: openai/omni-moderation-latest, api_base: '{base}', api_key: oracle-key}}\n    model_info: {{id: guard-one{info}}}\n"
    );
    installed(state_for(&config(&source)))
}

// router.get_model_list resolves model_group_alias, so only the router's moderation branch sends the alias to the guard deployment
#[tokio::test]
async fn router_moderation_alias_reaches_the_aliased_group() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let state = guard_state(
        &format!("http://{address}/v1"),
        "",
        "router_settings:\n  model_group_alias: {omni-alias: guard}\n",
    );
    let reply = exchange(
        routes(&state),
        request(
            "/v1/moderations",
            r#"{"model":"omni-alias","input":"hello"}"#,
        ),
        record_requests(listener, vec![(200, answer("0.5"))]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", body_text(&reply));
    let sent = reply.sent.first().expect("provider request");
    assert!(sent.starts_with("POST /v1/moderations "), "{sent}");
    assert!(sent.contains("Bearer oracle-key"), "{sent}");
    assert!(
        sent.contains(r#""model":"omni-moderation-latest""#),
        "{sent}"
    );
    assert_eq!(header_text(&reply, "x-litellm-model-id"), Some("guard-one"));
}

// route_request's blocked-model check raises PermissionDeniedError, whose type and param the handler's except writes as null
#[tokio::test]
async fn router_moderation_for_a_blocked_group_answers_permission_denied() {
    let state = guard_state("http://127.0.0.1:1/v1", ", blocked: true", "");
    let reply = exchange(
        routes(&state),
        request("/v1/moderations", GUARD_BODY),
        ready(Vec::new()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", body_text(&reply));
    let error = error_details(&reply);
    assert_eq!(
        error.message,
        "litellm.PermissionDeniedError: Model is blocked"
    );
    assert_eq!(error.kind, None);
    assert_eq!(error.param, None);
    assert_eq!(error.code, "403");
    assert_eq!(call_id(&reply), Some("caller-id"));
    assert!(reply.sent.is_empty());
}

// a group whose only deployment cools raises RouterRateLimitError: its type, the "None" param, code 429 and no retry-after
#[tokio::test]
async fn router_moderation_for_a_cooled_group_answers_the_router_rate_limit() {
    let state = guard_state("http://127.0.0.1:1/v1", "", "");
    let runtime = state.token_limits.as_ref().expect("the routing runtime");
    runtime
        .cooldowns
        .cooldowns
        .add("guard-one", "limited", 429, Some(30.0_f64))
        .await
        .expect("the cooldown is stored");
    let reply = exchange(
        routes(&state),
        request("/v1/moderations", GUARD_BODY),
        ready(Vec::new()),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        body_text(&reply)
    );
    let error = error_details(&reply);
    assert!(
        error
            .message
            .starts_with("No deployments available for selected model, Try again in "),
        "{}",
        error.message
    );
    assert!(
        error
            .message
            .contains("All deployments for selected model are in cooldown."),
        "{}",
        error.message
    );
    assert_eq!(error.kind.as_deref(), Some("all_deployments_in_cooldown"));
    assert_eq!(error.param.as_deref(), Some("None"));
    assert_eq!(error.code, "429");
    assert_eq!(call_id(&reply), Some("caller-id"));
    assert_eq!(header_text(&reply, "retry-after"), None);
    assert!(reply.sent.is_empty());
}
