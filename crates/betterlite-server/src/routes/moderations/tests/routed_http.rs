use std::future::ready;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply as provider_reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::executors::GenericExecutors;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use tokio::net::TcpListener;

use super::super::routes;
use super::{
    answer, body_text, call_id, config, error_details, exchange, header_text, installed,
    record_requests, request,
};
use crate::app::inference::router_calls::calls_over;
use crate::app::inference::router_completion::{proxy_seam, router_completion};
use crate::routes::tests::state_for;
use crate::state::ServerState;

const GUARD_BODY: &str = r#"{"model":"guard","input":"hello"}"#;

#[tokio::test]
async fn user_config_selects_the_moderation_deployment() {
    let response = provider_reply(
        "200 OK",
        &[("content-type", "application/json")],
        &answer("0.5"),
    );
    let upstream = serve(response, Duration::ZERO).unwrap();
    let state = guard_state(
        "http://127.0.0.1:1/v1",
        "",
        "general_settings: {allow_client_side_credentials: true}\n",
    );
    let body = format!(
        r#"{{"model":"guard","input":"hello","user_config":{{"model_list":[{{"model_name":"guard","model_info":{{"id":"client-guard"}},"litellm_params":{{"model":"openai/omni-moderation-latest","api_base":"http://{}/v1","api_key":"user-key"}}}}]}}}}"#,
        upstream.address
    );
    let result = exchange(
        routes(&state),
        request("/v1/moderations", &body),
        ready(Vec::new()),
    )
    .await;
    assert_eq!(result.status, StatusCode::OK, "{}", body_text(&result));
    assert_eq!(
        header_text(&result, "x-litellm-model-id"),
        Some("client-guard")
    );
    let sent = upstream.finish().unwrap();
    assert!(
        sent.line.starts_with("POST /v1/moderations "),
        "{}",
        sent.line
    );
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer user-key")
    );
    assert!(!sent.body.contains("user_config"));
    assert!(sent.body.contains(r#""input":"hello""#));
}

#[tokio::test]
async fn user_config_keeps_unrelated_moderation_options_unsupported() {
    let state = guard_state(
        "http://127.0.0.1:1/v1",
        "",
        "general_settings: {allow_client_side_credentials: true}\n",
    );
    let body = r#"{"model":"guard","input":"hello","user_config":{},"unknown_option":1}"#;
    let result = exchange(
        routes(&state),
        request("/v1/moderations", body),
        ready(Vec::new()),
    )
    .await;
    assert_eq!(result.status, StatusCode::BAD_REQUEST);
    assert!(error_details(&result).message.contains("unknown_option"));
}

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

// the moderation executor the call type table runs, keeping the arguments it was handed
struct RecordedModeration {
    seen: Arc<Mutex<Vec<RequestMap>>>,
}

#[async_trait]
impl GenericCallExecutor for RecordedModeration {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        self.seen.lock().expect("the record").push(request.args);
        let body = serde_json::from_str(&answer("0.5")).expect("the moderation body");
        Ok(GenericOutcome::Json(body))
    }
}

// router.amoderation's _update_kwargs_before_fallbacks writes metadata.model_group and a trace id even for a model outside the model_list, which the direct SDK branch never does
#[tokio::test]
async fn router_moderation_outside_the_model_list_carries_the_router_metadata() {
    let state = guard_state("http://127.0.0.1:1/v1", "", "");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seam = proxy_seam(&state).expect("the seam");
    let mut calls = calls_over(
        &state,
        &seam,
        router_completion(&state).expect("the completion"),
    )
    .expect("the router calls");
    let table = Arc::get_mut(&mut calls.call_types).expect("the only table handle");
    let executor: Arc<dyn GenericCallExecutor> = Arc::new(RecordedModeration {
        seen: Arc::clone(&seen),
    });
    table.executors =
        GenericExecutors::new(vec![("moderation".to_owned(), executor)]).expect("one executor");
    state.shared.router_calls.get_or_init(|| calls);
    let reply = exchange(
        routes(&state),
        request(
            "/v1/moderations",
            r#"{"model":"omni-moderation-latest","input":"hello"}"#,
        ),
        ready(Vec::new()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", body_text(&reply));
    let recorded = seen.lock().expect("the record").clone();
    let [args] = recorded.as_slice() else {
        panic!("the table ran the executor {} times", recorded.len());
    };
    let Some(Json::Object(metadata)) = args.get("metadata") else {
        panic!("the router wrote no metadata: {args:?}");
    };
    assert_eq!(
        metadata.get("model_group"),
        Some(&Json::Text(String::from("omni-moderation-latest")))
    );
    assert!(
        matches!(args.get("litellm_trace_id"), Some(Json::Text(_))),
        "{args:?}"
    );
    assert_eq!(
        args.get("model"),
        Some(&Json::Text(String::from("omni-moderation-latest")))
    );
}
