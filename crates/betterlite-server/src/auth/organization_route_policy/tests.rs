#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use betterlite_auth::organization_route_policy::membership::{OrganizationMembership, RouteUser};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::user_repository::projection::user_record_to_model;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use secrecy::SecretString;
use tower::ServiceExt as _;

use super::{OrganizationPolicyStageInput, OrganizationRouteRule, stage_input};
use crate::auth::auth_identity::{
    AuthBackend, AuthContext, INSTALLED_STAGES, StageFailure, StageInput, dispatch,
};
use crate::auth::auth_route_policy::{
    AuthRoutePolicyRule, RoutePolicyStageInput, run_stage, stage_input as route_policy_stage_input,
};
use crate::auth::auth_tag_budgets::{TagBudgetRule, TagBudgetStageInput};
use crate::auth::stage_request::StageRequest;
use crate::routes;
use crate::routes::tests::state_for;

const TEAM_CREATE_ROUTE: &str = "/team/new";
const MASTER_KEY: &str = "secret-master-key";

fn route_user() -> RouteUser {
    RouteUser {
        user_role: None,
        organization_memberships: Some(vec![OrganizationMembership {
            organization_id: Some("org-a".to_owned()),
            user_role: Some("org_admin".to_owned()),
        }]),
    }
}

fn organization_body(organization_id: &str) -> JsonObject {
    let mut body = JsonObject::new();
    body.insert(
        "organization_id".to_owned(),
        Json::Text(organization_id.to_owned()),
    );
    body
}

fn master_context(master_key: &SecretString) -> AuthContext {
    let Ok(context) = dispatch(
        AuthBackend::MasterKey,
        &StageInput::MasterKey(Some(master_key.clone())),
        master_key,
    ) else {
        panic!("the master key stage authenticates");
    };
    context
}

fn policy_stage_input(context: AuthContext, body: JsonObject) -> StageInput {
    StageInput::OrganizationRoutePolicy(Box::new(OrganizationPolicyStageInput {
        context,
        user: Some(route_user()),
        route: TEAM_CREATE_ROUTE.to_owned(),
        body,
    }))
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

// the real router with its auth chain, a handler that records whether it ran, and the rule the auth service would insert
async fn run_request(
    rule: OrganizationRouteRule,
    body: &'static str,
) -> (StatusCode, String, bool) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: secret-master-key\n")
    .unwrap();
    let application = routes::router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new().route(TEAM_CREATE_ROUTE, post(mark_called)),
        Router::new(),
    )
    .layer(Extension(Arc::new(rule)));
    let reached = Arc::new(AtomicBool::new(false));
    let mut request = Request::builder()
        .method("POST")
        .uri(TEAM_CREATE_ROUTE)
        .header(header::AUTHORIZATION, "Bearer secret-master-key")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    request.extensions_mut().insert(Arc::clone(&reached));
    let response = application.oneshot(request).await.unwrap();
    let status = response.status();
    let answer = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (
        status,
        String::from_utf8(answer.to_vec()).unwrap(),
        reached.load(Ordering::Acquire),
    )
}

#[test]
fn stage_is_registered() {
    let position = INSTALLED_STAGES
        .iter()
        .position(|stage| *stage == AuthBackend::OrganizationRoutePolicy);
    let after_team_budgets = INSTALLED_STAGES
        .iter()
        .position(|stage| *stage == AuthBackend::TeamBudgetAdmission)
        .map(|index| index.saturating_add(1));
    assert_eq!(position, after_team_budgets);
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let denied = policy_stage_input(master_context(&master_key), JsonObject::new());
    let Err(StageFailure::OrganizationRoutePolicy(exception)) =
        dispatch(AuthBackend::OrganizationRoutePolicy, &denied, &master_key)
    else {
        panic!("the B732 constructor dispatches to the production organization policy stage");
    };
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param, Some("organization_id".to_owned()));
    assert_eq!(exception.code, "401");
    // an org admin that names its organization passes the same constructor
    let admitted = policy_stage_input(master_context(&master_key), organization_body("org-a"));
    let Ok(forwarded) = dispatch(AuthBackend::OrganizationRoutePolicy, &admitted, &master_key)
    else {
        panic!("the organization policy admits the selected organization");
    };
    assert_eq!(forwarded.principal.subject, "master_key");
    let wrong_stage = StageInput::MasterKey(Some(master_key.clone()));
    assert!(matches!(
        dispatch(
            AuthBackend::OrganizationRoutePolicy,
            &wrong_stage,
            &master_key
        ),
        Err(StageFailure::Authentication(_))
    ));
}

// the stage the auth pipeline builds for one request, with the rule the auth service would have inserted
fn stage_for(
    route: &str,
    body: &'static str,
    user: Option<RouteUser>,
) -> OrganizationPolicyStageInput {
    let mut request = Request::builder()
        .method("POST")
        .uri(route)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    request
        .extensions_mut()
        .insert(Arc::new(OrganizationRouteRule { user }));
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let context = master_context(&master_key);
    let bytes = Bytes::from_static(body.as_bytes());
    let Ok(StageInput::OrganizationRoutePolicy(stage)) =
        stage_input(&request, Some(&context), Some(&bytes))
    else {
        panic!("the organization route policy builds its own stage input");
    };
    *stage
}

#[test]
fn stage_input_parses_only_the_routes_that_read_the_organization() {
    let body = "{\"organization_id\":\"org-a\"}";
    // /team/new asks for the selected organization, so the parsed body reaches the policy
    let team_create = stage_for(TEAM_CREATE_ROUTE, body, Some(route_user()));
    assert_eq!(team_create.route, TEAM_CREATE_ROUTE);
    assert_eq!(
        team_create.body.get("organization_id"),
        Some(&Json::Text("org-a".to_owned()))
    );
    // an org admin route reads the selected organization too
    let organization = stage_for("/organization/info", body, Some(route_user()));
    assert_eq!(
        organization.body.get("organization_id"),
        Some(&Json::Text("org-a".to_owned()))
    );
    // no other route pays for parsing the body, even when the user is resolved
    let chat = stage_for("/v1/chat/completions", body, Some(route_user()));
    assert!(chat.body.is_empty());
    // without a user the stage has nothing to check, so no route parses the body
    let anonymous = stage_for(TEAM_CREATE_ROUTE, body, None);
    assert!(anonymous.body.is_empty());
}

#[tokio::test]
async fn failure_stops_downstream() {
    let rule = OrganizationRouteRule {
        user: Some(route_user()),
    };
    let (status, body, reached) = run_request(rule, "").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("\"type\":\"auth_error\""), "{body}");
    assert!(body.contains("\"param\":\"organization_id\""), "{body}");
    assert!(body.contains("\"code\":\"401\""), "{body}");
    assert!(
        body.contains("You are part of multiple organizations: org-a"),
        "{body}"
    );
    assert!(!reached);
}

#[tokio::test]
async fn admitted_request_reaches_downstream() {
    let rule = OrganizationRouteRule {
        user: Some(route_user()),
    };
    let (status, body, reached) = run_request(rule, "{\"organization_id\":\"org-a\"}").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, "reached");
    assert!(reached);
}

#[test]
fn mismatched_prefetched_stage_is_rejected() {
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let input = StageInput::AuthTagBudgets(Box::new(TagBudgetStageInput {
        context: master_context(&master_key),
        rule: Arc::new(TagBudgetRule::default()),
        database: false,
    }));
    assert!(matches!(
        dispatch(AuthBackend::AuthKeyBudgets, &input, &master_key),
        Err(StageFailure::Authentication(_))
    ));
    let Ok(context) = dispatch(AuthBackend::AuthTagBudgets, &input, &master_key) else {
        panic!("matching prefetched stages preserve the caller");
    };
    assert_eq!(context.principal.subject, "master_key");
}

fn route_policy_stage(route: &str, method: &str) -> RoutePolicyStageInput {
    let record: BTreeMap<String, JsonData> =
        serde_json::from_str(r#"{"user_id":"user-1"}"#).unwrap();
    let row: JsonData =
        serde_json::from_str(r#"{"user_id":"user-1","user_role":"internal_user"}"#).unwrap();
    let rule = AuthRoutePolicyRule {
        token: Some(UserAPIKeyAuth::construct(AuthInput::Dict(record)).unwrap()),
        user: Some(user_record_to_model(Some(&row)).unwrap().unwrap()),
    };
    let mut request = Request::builder()
        .method(method)
        .uri(route)
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(Arc::new(rule));
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let context = master_context(&master_key);
    let Ok(StageInput::AuthRoutePolicy(stage)) =
        route_policy_stage_input(&request, Some(&context), None)
    else {
        panic!("the route policy builds its own stage input");
    };
    *stage
}

#[test]
fn query_fills_an_empty_body() {
    let request = Request::get("/organization/info?organization_id=org-1")
        .body(Body::empty())
        .unwrap();
    let bytes = Bytes::new();
    let facts = StageRequest::read(&request, Some(&bytes));
    assert_eq!(
        facts.body.get("organization_id"),
        Some(&Json::Text("org-1".to_owned()))
    );
    let unbuffered = StageRequest::read(&request, None);
    assert_eq!(
        unbuffered.body.get("organization_id"),
        Some(&Json::Text("org-1".to_owned()))
    );
}

#[test]
fn body_values_win_over_query_parameters() {
    let request =
        Request::post("/organization/member_update?organization_id=query&user_id=query-user")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::empty())
            .unwrap();
    let bytes = Bytes::from_static(br#"{"organization_id":"body"}"#);
    let facts = StageRequest::read(&request, Some(&bytes));
    assert_eq!(
        facts.body.get("organization_id"),
        Some(&Json::Text("body".to_owned()))
    );
    assert_eq!(
        facts.body.get("user_id"),
        Some(&Json::Text("query-user".to_owned()))
    );
}

#[test]
fn unparsable_body_takes_no_query_parameters() {
    let request = Request::post("/organization/member_update?organization_id=query")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::empty())
        .unwrap();
    let bytes = Bytes::from_static(b"not json");
    let facts = StageRequest::read(&request, Some(&bytes));
    assert!(facts.body.is_empty());
}

#[test]
fn repeated_query_name_keeps_its_first_value() {
    let request = Request::get("/organization/info?organization_id=first&organization_id=second")
        .body(Body::empty())
        .unwrap();
    let facts = StageRequest::read(&request, None);
    assert_eq!(
        facts.body.get("organization_id"),
        Some(&Json::Text("first".to_owned()))
    );
}

#[test]
fn vector_store_route_fills_its_ids_from_the_path() {
    let request = Request::get("/vector_stores/vs-1/files")
        .body(Body::empty())
        .unwrap();
    let facts = StageRequest::read(&request, Some(&Bytes::new()));
    assert_eq!(
        facts.body.get("vector_store_id"),
        Some(&Json::Text("vs-1".to_owned()))
    );
    assert_eq!(
        facts.body.get("vector_store_ids"),
        Some(&Json::List(vec![Json::Text("vs-1".to_owned())]))
    );
}

#[test]
fn organization_routes_wait_for_the_admission_organization_check() {
    let context = run_stage(&route_policy_stage("/organization/info", "GET")).unwrap();
    assert_eq!(context.principal.subject, "master_key");
}

#[test]
fn other_routes_still_run_the_early_policy() {
    let failure = run_stage(&route_policy_stage("/user/new", "POST"));
    assert!(matches!(failure, Err(StageFailure::AuthRoutePolicy(_))));
}
