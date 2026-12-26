#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::Request;
use axum::routing::post;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use secrecy::SecretString;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::AdmissionFacts;
use super::key_model::install_key_model_rule;
use crate::auth::entity_model_access::EntityModelRule;
use crate::auth_context::testing::master_caller;
use crate::routes::tests::{empty_config, snapshot_over, state_for};

async fn capture(mut request: Request<Body>) -> String {
    let found = super::path_models(&mut request).await;
    let model = found.model.unwrap_or_default();
    let name = found.name.unwrap_or_default();
    format!("{model}|{name}")
}

// the path extractors LiteLLM reads as deployment "model" and "model_name"
#[tokio::test]
async fn path_models_reads_the_model_and_name_segments() {
    let application = Router::new().route("/deployment/{model}/{model_name}", post(capture));
    let response = application
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/deployment/gpt-4/primary")
                .body(Body::empty())
                .expect("the request builds"),
        )
        .await
        .expect("the router answers");
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(body.to_vec()).expect("the response body is UTF-8");
    assert_eq!(text, "gpt-4|primary");
}

#[tokio::test]
async fn key_model_follows_a_swapped_cost_map() {
    let state = state_for(&empty_config());
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(&state, || None, &TaskTracker::new())
        .expect("the shared ports build without a database");
    let token = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
        .expect("an empty key record builds");
    let context = master_caller();
    let bytes = Bytes::new();
    let facts = AdmissionFacts {
        token: &token,
        context: &context,
        bytes: &bytes,
        master: None,
        force_virtual_key_checks: false,
        stage_loop: true,
        api_key: SecretString::from("sk-key-model"),
        cli_model: None,
    };
    let mut request = Request::post("/v1/chat/completions")
        .body(Body::empty())
        .expect("the request builds");
    install_key_model_rule(&mut request, &state, &ports, &facts).expect("the rule installs");
    let rule = request
        .extensions()
        .get::<Arc<EntityModelRule>>()
        .expect("the rule is on the request");
    let provider = rule.provider.as_ref().expect("the rule infers providers");
    let model = "key-model-only-the-new-map-lists";
    assert!(provider.identify(model).is_none());
    state.shared.model_cost.store(snapshot_over(
        r#"{"key-model-only-the-new-map-lists": {"litellm_provider": "anthropic"}}"#,
    ));
    let identified = provider
        .identify(model)
        .expect("the swapped map names the model");
    assert_eq!(identified.provider, "anthropic");
}
