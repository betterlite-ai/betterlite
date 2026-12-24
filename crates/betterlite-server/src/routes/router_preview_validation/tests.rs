#![cfg(test)]

use super::{AVAILABILITY, Access, routes, validation};
use crate::{
    auth::{auth_identity::AuthContext, route_match::admit},
    auth_context::testing::{caller_through_key_stage, master_caller},
    routes::tests::{empty_config, state_for},
    server::{chat_setup::chat_executor, shared_state::shared},
    state::{ServerState, shared::Shared},
};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use betterlite_config::{sections::deployment_construction::RouterConstruction, types::Config};
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::member_router_writes::fixtures::{TeamSpec, team};
use rand::{SeedableRng as _, rngs::StdRng};
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::Arc;
use tower::ServiceExt as _;

fn server_with<Setup>(config: &Config, setup: Setup) -> Arc<ServerState>
where
    Setup: FnOnce(&mut Shared),
{
    let chat = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(2)).unwrap();
    let mut services = shared(
        Arc::clone(&chat.bundled_catalog),
        chat.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    setup(&mut services);
    Arc::new(ServerState::new(config, Arc::new(chat), Arc::new(services)))
}

async fn post(
    state: &Arc<ServerState>,
    caller: Option<AuthContext>,
    path: &str,
    body: Body,
) -> Response {
    let mut request = Request::post(path).header(header::CONTENT_TYPE, "application/json");
    if let Some(actor) = caller {
        request = request.extension(actor);
    }
    routes(state)
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap()
}

#[rstest]
#[case::unavailable(
    AVAILABILITY,
    503,
    r#"{"detail":"Auto-router availability is unavailable"}"#
)]
#[case::validate(VALIDATION, 200, r#"{"valid":true,"error":null}"#)]
#[tokio::test]
async fn router_preview_validation_behaviors(
    #[case] path: &'static str,
    #[case] status: u16,
    #[case] body: &str,
) {
    admit(path, "POST").unwrap();
    let server = state_for(&empty_config());
    let caller = master_caller();
    let response = post(
        &server,
        Some(caller),
        path,
        Body::from(r#"{"complexity_router_config":{}}"#),
    )
    .await;
    assert_eq!(response.status().as_u16(), status);
    assert_eq!(to_bytes(response.into_body(), 1024).await.unwrap(), body);
}

#[tokio::test]
async fn router_preview_validation_boundaries() {
    let server = state_for(&empty_config());
    let caller = master_caller();
    let key = caller.principal.source_key.0.as_ref().unwrap();
    let member = team(&TeamSpec::default()).unwrap();
    let access = || Access::Member(Box::new(member.clone()));
    let invalid = serde_json::from_str(r#"{"semantic_keyword_matching":true}"#).unwrap();
    let response = Box::pin(validation(&server, key, access(), invalid))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let offline = Box::pin(validation(&server, key, access(), JsonObject::new()))
        .await
        .unwrap_err();
    assert_eq!(offline.rejection().status, StatusCode::SERVICE_UNAVAILABLE);
    server
        .shared
        .router
        .install_from_config(&server.config, false, RouterConstruction::default())
        .unwrap();
    let no_database = Box::pin(validation(&server, key, access(), JsonObject::new()))
        .await
        .unwrap_err();
    assert_eq!(
        no_database.rejection().status,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

const VALIDATION: &str = "/auto_router/validate_complexity_router_config";

mod anonymous;
mod catalog;
mod members;
mod requests;
