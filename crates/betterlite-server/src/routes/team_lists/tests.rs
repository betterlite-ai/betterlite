#![cfg(test)]

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::decoder::TeamRecordError;
use betterlite_server_management::team_list_query::conditions::TeamIdSearchMatch;
use betterlite_server_management::team_list_query::{TeamListQueryError, TeamListRejection};
use rstest::rstest;
use tower::ServiceExt as _;

use super::query::{decode_legacy_query, decode_ui_query, decode_v2_query, query_int};
use super::wrapper::{managed_route, management_failure};
use super::*;
use crate::routes::tests::{empty_config, state_for};
use crate::tracing_routes::router::ValidationBody;

// the decode helpers' error body carries no Debug, so a failed decode reports its serialized JSON
fn decoded<T>(result: Result<T, ValidationBody>) -> T {
    match result {
        Ok(params) => params,
        Err(body) => panic!(
            "the query should decode: {}",
            serde_json::to_string(&body).expect("the validation body serializes")
        ),
    }
}

#[test]
fn v2_query_binds_defaults() {
    let defaults = decoded(decode_v2_query(None));
    assert_eq!(defaults.page, 1);
    assert_eq!(defaults.page_size, 10);
    assert_eq!(defaults.search_team_id_match, TeamIdSearchMatch::Exact);
    assert_eq!(defaults.sort_order, "asc");
    assert!(defaults.user_id.is_none());
    assert!(defaults.organization_id.is_none());
    assert!(defaults.team_id.is_none());
    assert!(defaults.team_alias.is_none());
    assert!(defaults.search.is_none());
    assert!(defaults.sort_by.is_none());
    assert!(defaults.status.is_none());
}

#[test]
fn v2_query_binds_the_last_value() {
    // Starlette reads the last value of a repeated query parameter
    let bound = decoded(decode_v2_query(Some(
        "page=2&page=3&page_size=25&sort_order=desc&status=deleted&search=abc&user_id=u1&team_id=t1&team_alias=alpha&organization_id=org-1",
    )));
    assert_eq!(bound.page, 3);
    assert_eq!(bound.page_size, 25);
    assert_eq!(bound.sort_order, "desc");
    assert_eq!(bound.status.as_deref(), Some("deleted"));
    assert_eq!(bound.search.as_deref(), Some("abc"));
    assert_eq!(bound.user_id.as_deref(), Some("u1"));
    assert_eq!(bound.team_id.as_deref(), Some("t1"));
    assert_eq!(bound.team_alias.as_deref(), Some("alpha"));
    assert_eq!(bound.organization_id.as_deref(), Some("org-1"));
}

#[test]
fn v2_query_accepts_each_search_match_and_the_page_bounds() {
    let exact = decoded(decode_v2_query(Some("search_team_id_match=exact")));
    assert_eq!(exact.search_team_id_match, TeamIdSearchMatch::Exact);
    let prefix = decoded(decode_v2_query(Some("search_team_id_match=prefix")));
    assert_eq!(prefix.search_team_id_match, TeamIdSearchMatch::Prefix);
    let lowest = decoded(decode_v2_query(Some("page=1&page_size=1")));
    assert_eq!(lowest.page, 1);
    assert_eq!(lowest.page_size, 1);
    let highest = decoded(decode_v2_query(Some("page_size=100")));
    assert_eq!(highest.page_size, 100);
}

#[test]
fn v2_query_reports_every_pydantic_issue() {
    let body =
        decode_v2_query(Some("page=0&page_size=101&search_team_id_match=contains")).unwrap_err();
    let kinds: Vec<&str> = body.detail.iter().map(|issue| issue.kind).collect();
    assert_eq!(
        kinds,
        ["literal_error", "greater_than_equal", "less_than_equal"]
    );
    assert_eq!(
        body.detail[0].loc,
        vec![String::from("query"), String::from("search_team_id_match")]
    );
    assert_eq!(body.detail[0].msg, "Input should be 'exact' or 'prefix'");
    assert_eq!(
        body.detail[1].msg,
        "Input should be greater than or equal to 1"
    );
    assert_eq!(
        body.detail[2].msg,
        "Input should be less than or equal to 100"
    );
    let text = serde_json::to_string(&body).unwrap();
    assert_eq!(
        text,
        r#"{"detail":[{"type":"literal_error","loc":["query","search_team_id_match"],"msg":"Input should be 'exact' or 'prefix'"},{"type":"greater_than_equal","loc":["query","page"],"msg":"Input should be greater than or equal to 1"},{"type":"less_than_equal","loc":["query","page_size"],"msg":"Input should be less than or equal to 100"}]}"#
    );
    let zero = decode_v2_query(Some("page_size=0")).unwrap_err();
    let zero_kinds: Vec<&str> = zero.detail.iter().map(|issue| issue.kind).collect();
    assert_eq!(zero_kinds, ["greater_than_equal"]);
    assert_eq!(
        zero.detail[0].loc,
        vec![String::from("query"), String::from("page_size")]
    );
}

#[test]
fn ui_query_reports_its_bounds() {
    let defaults = decoded(decode_ui_query(None));
    assert_eq!(defaults.page, 1);
    assert_eq!(defaults.page_size, 50);
    let body = decode_ui_query(Some("page=-1&page_size=0")).unwrap_err();
    let kinds: Vec<&str> = body.detail.iter().map(|issue| issue.kind).collect();
    assert_eq!(kinds, ["greater_than_equal", "greater_than_equal"]);
    assert_eq!(
        body.detail[0].loc,
        vec![String::from("query"), String::from("page")]
    );
    assert_eq!(
        body.detail[1].loc,
        vec![String::from("query"), String::from("page_size")]
    );
    let too_many = decode_ui_query(Some("page_size=101")).unwrap_err();
    let too_many_kinds: Vec<&str> = too_many.detail.iter().map(|issue| issue.kind).collect();
    assert_eq!(too_many_kinds, ["less_than_equal"]);
    assert_eq!(
        too_many.detail[0].loc,
        vec![String::from("query"), String::from("page_size")]
    );
    assert_eq!(
        too_many.detail[0].msg,
        "Input should be less than or equal to 100"
    );
}

#[test]
fn ui_query_binds_filters_and_accepts_its_bounds() {
    let bound = decoded(decode_ui_query(Some(
        "team_id=ALP&team_alias=team&page=1&page_size=1",
    )));
    assert_eq!(bound.team_id.as_deref(), Some("ALP"));
    assert_eq!(bound.team_alias.as_deref(), Some("team"));
    assert_eq!(bound.page, 1);
    assert_eq!(bound.page_size, 1);
    let highest = decoded(decode_ui_query(Some("page_size=100")));
    assert_eq!(highest.page_size, 100);
}

#[test]
fn legacy_query_binds_both_strings_without_validation() {
    let params = decode_legacy_query(Some("user_id=u1&organization_id=org&page=0"));
    assert_eq!(params.user_id.as_deref(), Some("u1"));
    assert_eq!(params.organization_id.as_deref(), Some("org"));
    let repeated = decode_legacy_query(Some("user_id=u1&user_id=u2"));
    assert_eq!(repeated.user_id.as_deref(), Some("u2"));
    assert!(decode_legacy_query(None).user_id.is_none());
}

#[rstest]
#[case::plain("5", Some(5))]
#[case::padded(" 5 ", Some(5))]
#[case::zero_fraction("5.000", Some(5))]
#[case::negative_fraction("-5.0", Some(-5))]
#[case::signed_fraction("+5.0", Some(5))]
#[case::underscored("1_0", Some(10))]
#[case::underscored_fraction("1_0.00", Some(10))]
#[case::positive_overflow("99999999999999999999", Some(i64::MAX))]
#[case::negative_overflow("-99999999999999999999", Some(i64::MIN))]
#[case::fraction("5.5", None)]
#[case::trailing_dot("5.", None)]
#[case::leading_dot(".5", None)]
#[case::text("abc", None)]
#[case::zero_dot(".0", None)]
#[case::double_sign("--5", None)]
fn pydantic_int_binding_accepts_integral_text_only(
    #[case] text: &str,
    #[case] expected: Option<i64>,
) {
    assert_eq!(query_int(text), expected, "{text:?}");
}

#[test]
fn failures_map_to_their_status_codes() {
    assert_eq!(status_of(400), StatusCode::BAD_REQUEST);
    assert_eq!(status_of(401), StatusCode::UNAUTHORIZED);
    assert_eq!(status_of(403), StatusCode::FORBIDDEN);
    assert_eq!(status_of(404), StatusCode::NOT_FOUND);
    assert_eq!(status_of(500), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(status_of(418), StatusCode::INTERNAL_SERVER_ERROR);
    let invalid = route_failure(&TeamListError::InvalidStatus);
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    let rejected = TeamListError::Query(TeamListQueryError::Rejected(
        TeamListRejection::NotTeamMember {
            team_id: String::from("t1"),
        },
    ));
    assert_eq!(route_failure(&rejected).status(), StatusCode::NOT_FOUND);
    let broken_row = serde_json::from_str::<JsonData>("{").unwrap_err();
    assert_eq!(
        route_failure(&TeamListError::KeyRow(broken_row)).status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let ui = ui_failure(&UiError::Record(TeamRecordError::NotAnObject));
    assert_eq!(ui.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        no_db(StatusCode::BAD_REQUEST, DB_NOT_CONNECTED).status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(internal_error().status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[test]
fn teams_response_serves_the_page_and_maps_the_error() {
    let served = teams_response(Ok(Vec::<u8>::new()));
    assert_eq!(served.status(), StatusCode::OK);
    let failed = teams_response::<()>(Err(TeamListError::InvalidStatus));
    assert_eq!(failed.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn managed_list_answers_each_route_without_a_database() {
    let state = TeamListState {
        store: None,
        lookup: None,
        availability: Availability::default(),
    };
    let v2 = managed_list(&state, None, None, ManagedParams::V2(V2Params::default())).await;
    assert_eq!(v2.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let legacy = managed_list(
        &state,
        None,
        None,
        ManagedParams::Legacy(LegacyParams::default()),
    )
    .await;
    assert_eq!(legacy.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn managed_route_runs_the_handler_through_the_wrapper() {
    let auth = default_management_auth(None).unwrap();
    let call = ManagementCall {
        function_name: "list_team",
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: None,
        parent_otel_span: None,
        http_request: None,
    };
    let served: Result<u8, TeamListError> = managed_route(call, &auth, async { Ok(7_u8) }).await;
    assert_eq!(served.unwrap(), 7);
    let failed_call = ManagementCall {
        function_name: "list_team_v2",
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: None,
        parent_otel_span: None,
        http_request: None,
    };
    let failed: Result<u8, TeamListError> = managed_route(failed_call, &auth, async {
        Err(TeamListError::InvalidStatus)
    })
    .await;
    assert_eq!(
        failed.unwrap_err().to_string(),
        "Invalid status value. Currently only 'deleted' is supported."
    );
}

#[test]
fn management_failure_names_each_exception() {
    let invalid = management_failure(TeamListError::InvalidStatus);
    assert_eq!(invalid.exception.class_name, "HTTPException");
    assert_eq!(invalid.exception.status_code, Some(400));
    assert_eq!(invalid.exception.response_status_code, Some(400));
    assert_eq!(
        invalid.exception.message.as_deref(),
        Some("Invalid status value. Currently only 'deleted' is supported.")
    );
    let refused = management_failure(TeamListError::Query(TeamListQueryError::Rejected(
        TeamListRejection::OrgScope,
    )));
    assert_eq!(refused.exception.class_name, "HTTPException");
    assert_eq!(refused.exception.status_code, Some(403));
    let broken_row = serde_json::from_str::<JsonData>("{").unwrap_err();
    let internal = management_failure(TeamListError::KeyRow(broken_row));
    assert_eq!(internal.exception.class_name, "Exception");
    assert_eq!(internal.exception.status_code, Some(500));
    assert_eq!(
        internal.exception.message.as_deref(),
        Some("a stored team key row cannot be read")
    );
}

#[tokio::test]
async fn ui_list_answers_without_a_database() {
    let state = TeamListState {
        store: None,
        lookup: None,
        availability: Availability::default(),
    };
    let response = ui_list(&state, &UiParams::default()).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn ui_database_failure_carries_the_search_error() {
    let response = ui_failure(&UiError::Database(DbError::NoDbConnected));
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert_eq!(
        text,
        r#"{"detail":"Error searching teams: No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys"}"#
    );
}

#[rstest]
#[case::v2("/v2/team/list")]
#[case::legacy("/team/list")]
#[case::ui("/team/filter/ui")]
#[tokio::test]
async fn the_route_table_serves_each_path_behind_auth(#[case] path: &str) {
    let config = empty_config();
    let state = state_for(&config);
    let application = routes(&state);
    let response = application
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
}

fn caller() -> AuthContext {
    let principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"user","roles":[],"auth_method":"api_key"}"#,
    )
    .expect("the test principal");
    AuthContext { principal }
}

#[rstest]
#[case::v2("/v2/team/list", StatusCode::INTERNAL_SERVER_ERROR)]
#[case::legacy("/team/list", StatusCode::BAD_REQUEST)]
#[case::ui("/team/filter/ui", StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn each_path_dispatches_to_its_own_route(#[case] path: &str, #[case] expected: StatusCode) {
    let state = TeamListState {
        store: None,
        lookup: None,
        availability: Availability::default(),
    };
    let application = router(state);
    let mut request = Request::get(path).body(Body::empty()).unwrap();
    request.extensions_mut().insert(caller());
    let response = application.oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected, "{path}");
}
