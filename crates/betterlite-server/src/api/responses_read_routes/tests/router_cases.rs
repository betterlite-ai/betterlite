#![cfg(test)]

use std::sync::Arc;

use axum::Router;
use axum::http::{Method, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::api::response_id_codecs::response::build_response_id;
use tokio::net::TcpListener;

use super::harness::{
    Answer, ProviderCall, config, error_member, exchange, no_cache_store, provider_request,
    read_state, routed_state, router_for,
};
use crate::api::responses_read_routes::processor::{ResponsesProcessor, ServerProcessor};
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::state::ServerState;

// what a by-id request answers and what reached the second deployment
pub(super) struct ByIdAnswer {
    pub(super) answer: Answer,
    pub(super) call: ProviderCall,
}

// two groups, so only the model id the response id encodes can pick the second deployment
fn two_groups(first: &str, second: &str) -> String {
    format!(
        "model_list:\n  - model_name: first-group\n    litellm_params: {{model: openai/first-model, api_base: '{first}', api_key: sk-first}}\n    model_info: {{id: dep-a}}\n  - model_name: second-group\n    litellm_params: {{model: openai/second-model, api_base: '{second}', api_key: sk-second}}\n    model_info: {{id: dep-b}}\ngeneral_settings:\n  master_key: sk-master\nrouter_settings:\n  num_retries: 0\n"
    )
}

async fn listener() -> (TcpListener, String) {
    let bound = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the provider listener");
    let address = bound.local_addr().expect("the provider address");
    (bound, format!("http://{address}/v1"))
}

// an installed router over both deployments, the second one's listener and the id that names it
pub(super) async fn by_id_server() -> (TcpListener, String, Arc<ServerState>) {
    let (_first, first_base) = listener().await;
    let (second, second_base) = listener().await;
    let server = routed_state(&config(&two_groups(&first_base, &second_base)));
    let encoded = build_response_id(Some("openai"), Some("dep-b"), "resp_upstream");
    (second, encoded, server)
}

// no completion_model, so the request reaches route_request with no model and only the id can route it
pub(super) fn by_id_router(
    server: &Arc<ServerState>,
    processor: Arc<dyn ResponsesProcessor>,
) -> Router {
    let (state, _recorder) = read_state(
        server,
        ModelDefaults::default(),
        processor,
        no_cache_store(),
    );
    router_for(state)
}

// a body without a model, so only the response id can route the call
pub(super) async fn by_id(method: Method, suffix: &str, status: u16, reply: &str) -> ByIdAnswer {
    let (second, encoded, server) = by_id_server().await;
    let processor = Arc::new(ServerProcessor {
        state: Arc::clone(&server),
    });
    let router = by_id_router(&server, processor);
    let path = format!("/v1/responses/{encoded}{suffix}");
    let request = provider_request(method, &path, "{}", &master_caller(), "router-call");
    let (answer, call) = exchange(&router, request, &second, status, reply).await;
    ByIdAnswer { answer, call }
}

pub(super) fn assert_served(answered: &ByIdAnswer, method: &Method) {
    let ByIdAnswer { answer, call } = answered;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(call.method, method.as_str());
    assert_eq!(
        answer.header("x-litellm-model-id").as_deref(),
        Some("dep-b")
    );
    assert_eq!(
        answer.header("x-litellm-call-id").as_deref(),
        Some("router-call")
    );
    assert_eq!(
        call.headers.get("authorization").map(String::as_str),
        Some("Bearer sk-second")
    );
}

// _handle_llm_api_exception's ProxyException: the provider's status, its code as text, its rate limit header and the call id header
pub(super) fn assert_failed(answered: &ByIdAnswer, status: u16) {
    let ByIdAnswer { answer, .. } = answered;
    assert_eq!(answer.status.as_u16(), status);
    assert_eq!(
        answer.header("x-ratelimit-remaining-requests").as_deref(),
        Some("7")
    );
    assert_eq!(
        error_member(&answer.json(), "code"),
        JsonValue::String(status.to_string())
    );
    assert_eq!(
        answer.header("x-litellm-call-id").as_deref(),
        Some("router-call")
    );
}
