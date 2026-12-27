#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::api::request_destination::RequestData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_mcp::request_context::legacy_callbacks::CallerCapture;
use betterlite_mcp::server_utils::synthetic::build_synthetic_mcp_request;
use betterlite_server_mcp::mcp::sampling_handler::ports::{
    SamplingBudgetCheck as _, SamplingBudgetRequest, SamplingEntities as _, SamplingPipeline as _,
};

use super::Gateway;
use crate::routes::tests::{empty_config, state_over};
use crate::shared_ports::tests::support::AgentDatabase;

#[tokio::test]
async fn sampling_keeps_header_tags() {
    let token = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let caller = CallerCapture {
        user_api_key_auth: Some(token.clone()),
        raw_headers: None,
        client_ip: None,
    };
    let gateway = Gateway::new(state_over(&empty_config(), None), caller).unwrap();
    let headers = [("X-LiteLLM-Tags".to_owned(), "docs,tools".to_owned())];
    let request =
        build_synthetic_mcp_request("/mcp/sampling/createMessage", Some(&headers), None, &[]);
    let input = serde_json::from_str(r#"{"model":"chat","metadata":{"tags":["docs"]}}"#).unwrap();
    let enriched = gateway.enrich(input, &request, &token).await.unwrap();
    let guarded = gateway.guardrails(enriched, &token).await.unwrap();
    let expected: RequestData =
        serde_json::from_str(r#"{"model":"chat","metadata":{"tags":["docs","tools"]}}"#).unwrap();
    assert_eq!(guarded, expected);
}

#[tokio::test]
async fn sampling_checks_stored_grants() {
    let db = AgentDatabase::start().await;
    db.run(
        r#"
        INSERT INTO "LiteLLM_TeamTable" (team_id,blocked) VALUES ('docs',true);
        INSERT INTO "LiteLLM_UserTable" (user_id,teams,models) VALUES ('amy','{}','{}');
        INSERT INTO "LiteLLM_ProjectTable" (project_id,created_by,updated_by,models)
            VALUES ('research','test','test','{}');
    "#,
    )
    .await;
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&empty_config(), Some(stores));
    let caller = CallerCapture {
        user_api_key_auth: None,
        raw_headers: None,
        client_ip: None,
    };
    let gateway = Gateway::new(state, caller).unwrap();
    let user = gateway.user("amy").await.unwrap().unwrap();
    assert_eq!(user.user_id, "amy");
    let project = gateway.project("research").await.unwrap().unwrap();
    assert_eq!(project.project_id, "research");
    let team = gateway.team("docs").await.unwrap().unwrap();
    assert!(team.fields.base.blocked);
    let mut body = RequestData::new();
    let request = build_synthetic_mcp_request("/mcp/sampling/createMessage", None, None, &[]);
    let token = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let error = gateway
        .common_checks(SamplingBudgetRequest {
            team: Some(&team),
            user: None,
            body: &mut body,
            request: &request,
            token: &token,
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("is blocked"), "{error}");
    drop(gateway);
    db.close().await;
}
