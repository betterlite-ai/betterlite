use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_repository::decoder::TeamRecordError;
use betterlite_server_management::team_list_query::{TeamListQueryError, TeamListRejection};
use tower::ServiceExt as _;

use super::query::{decode_legacy_query, decode_ui_query, decode_v2_query, query_int};
use super::*;
use crate::routes::tests::{empty_config, state_for};

#[test]
fn v2_query_binds_defaults_and_the_last_value() {
    let defaults = decode_v2_query(None).unwrap();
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
    // Starlette reads the last value of a repeated query parameter
    let bound = decode_v2_query(Some(
        "page=2&page=3&page_size=25&sort_order=desc&status=deleted&search=abc&user_id=u1&team_id=t1&team_alias=alpha&organization_id=org-1",
    ))
    .unwrap();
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
    let exact = decode_v2_query(Some("search_team_id_match=exact")).unwrap();
    assert_eq!(exact.search_team_id_match, TeamIdSearchMatch::Exact);
    let prefix = decode_v2_query(Some("search_team_id_match=prefix")).unwrap();
    assert_eq!(prefix.search_team_id_match, TeamIdSearchMatch::Prefix);
    let lowest = decode_v2_query(Some("page=1&page_size=1")).unwrap();
    assert_eq!(lowest.page, 1);
    assert_eq!(lowest.page_size, 1);
    let highest = decode_v2_query(Some("page_size=100")).unwrap();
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
    let kinds: Vec<&str> = zero.detail.iter().map(|issue| issue.kind).collect();
    assert_eq!(kinds, ["greater_than_equal"]);
    assert_eq!(
        zero.detail[0].loc,
        vec![String::from("query"), String::from("page_size")]
    );
}

#[test]
fn ui_query_reports_its_bounds() {
    let defaults = decode_ui_query(None).unwrap();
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
    let kinds: Vec<&str> = too_many.detail.iter().map(|issue| issue.kind).collect();
    assert_eq!(kinds, ["less_than_equal"]);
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
    let bound = decode_ui_query(Some("team_id=ALP&team_alias=team&page=1&page_size=1")).unwrap();
    assert_eq!(bound.team_id.as_deref(), Some("ALP"));
    assert_eq!(bound.team_alias.as_deref(), Some("team"));
    assert_eq!(bound.page, 1);
    assert_eq!(bound.page_size, 1);
    let highest = decode_ui_query(Some("page_size=100")).unwrap();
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

#[test]
fn pydantic_int_binding_accepts_integral_text_only() {
    assert_eq!(query_int("5"), Some(5));
    assert_eq!(query_int(" 5 "), Some(5));
    assert_eq!(query_int("5.000"), Some(5));
    assert_eq!(query_int("-5.0"), Some(-5));
    assert_eq!(query_int("5.5"), None);
    assert_eq!(query_int("5."), None);
    assert_eq!(query_int(".5"), None);
    assert_eq!(query_int("abc"), None);
    assert_eq!(query_int(".0"), None);
    assert_eq!(query_int("+5.0"), None);
    assert_eq!(query_int("99999999999999999999"), Some(i64::MAX));
    assert_eq!(query_int("-99999999999999999999"), Some(i64::MIN));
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
    let validation = validation_failure(ValidationBody { detail: Vec::new() });
    assert_eq!(validation.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(v2_no_db().status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        no_db(StatusCode::BAD_REQUEST, DB_NOT_CONNECTED).status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(internal_error().status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn the_route_table_serves_three_paths_behind_auth() {
    let config = empty_config();
    let state = state_for(&config);
    let application = routes(&state);
    for path in ["/v2/team/list", "/team/list", "/team/filter/ui"] {
        let response = application
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
}
