#![cfg(test)]

use std::collections::BTreeMap;
use std::iter::once;
use std::sync::Arc;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache, DualCacheSettings};
use betterlite_config::sections::settings::settings_rules::JsonValue;
use betterlite_config::ui_settings::UiSettingsDict;
use betterlite_db::database_availability::message::TRANSIENT_MESSAGE;
use betterlite_db::database_faults::{DbError as DatabaseFault, ErrorType};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::DbError;

use crate::key_query_plan::sql::SqlValue;
use crate::ui_settings_state::cache::UI_SETTINGS_CACHE_KEY;
use crate::ui_settings_state::repository::DatabaseUiSettingsRepository;
use crate::ui_settings_state::values::decision_object;
use crate::user_contracts::search::UserSearchTerm;
use crate::user_search_predicate::{user_search_sql, user_search_where, user_term_sql};
use crate::user_search_scope::answer::{DetailError, ProxyError, SearchBody, answer};
use crate::user_search_scope::error::{ScopeRejection, UserSearchError};
use crate::user_search_scope::outage::{backend_marks_outage, class_name};
use crate::user_search_scope::ports::{
    ScopeMembership, ScopeTeams as _, ScopeUser, ScopeUsers as _,
};
use crate::user_search_scope::postgres::{
    CachedScopeSettings, LookupScopeTeams, LookupScopeUsers, PostgresScopeSearch, scope_user,
};
use crate::user_search_scope::search::UserQuery;
use crate::user_search_scope::{FilteredUser, SearchDeps, SearchParams, ui_search};
use betterlite_server_base::key_fields::values::{InsensitiveContains, MatchMode};
use rstest::rstest;
use support::{
    FakeSearch, FakeSettings, FakeTeams, FakeUsers, SearchMode, SettingsMode, TeamMode, UserMode,
    default_params, filtered_params, filtered_user, params_for, params_with_team,
    params_with_user_id, principal, settings_with_flag, team_row, user_in,
    user_table_with_memberships,
};

mod postgres_support;
mod support;

type Fakes<'fakes> = (
    &'fakes FakeSettings,
    &'fakes FakeUsers,
    &'fakes FakeTeams,
    &'fakes FakeSearch,
);

async fn run(
    (settings, users, teams, search): Fakes<'_>,
    caller: &Principal,
    params: &SearchParams,
) -> Result<Vec<FilteredUser>, UserSearchError> {
    let deps = SearchDeps {
        database_connected: true,
        settings,
        users,
        teams,
        search,
    };
    ui_search(&deps, caller, params).await
}

#[rstest]
#[case::setting_absent(FakeSettings::value(UiSettingsDict::new()))]
#[case::setting_false(FakeSettings::flag(false))]
#[case::setting_null(FakeSettings::value(
    once(("scope_user_search_to_org".to_owned(), JsonValue::Null)).collect(),
))]
#[tokio::test]
async fn flag_absent_or_false_allows_authenticated_search(#[case] settings: FakeSettings) {
    let users = FakeUsers::failing(UserMode::NoDatabase);
    let teams = FakeTeams::failing(TeamMode::NoDatabase);
    let search = FakeSearch::rows(vec![filtered_user("u1", Some("u1@example.com"))]);
    let caller = principal(Some("caller"), None, &[]);
    let found = run(
        (&settings, &users, &teams, &search),
        &caller,
        &default_params(),
    )
    .await
    .unwrap();
    assert_eq!(found, vec![filtered_user("u1", Some("u1@example.com"))]);
    assert!(users.calls().is_empty());
    assert_eq!(search.queries()[0].organization_ids, None);
}

#[tokio::test]
async fn cached_truthy_flag_consumed() {
    let settings = FakeSettings::flag(true);
    let users = FakeUsers::found(user_in(&["org-a"]));
    let teams = FakeTeams::failing(TeamMode::NoDatabase);
    let search = FakeSearch::rows(vec![filtered_user("u1", None)]);
    let caller = principal(Some("caller"), None, &[]);
    let found = run(
        (&settings, &users, &teams, &search),
        &caller,
        &SearchParams::default(),
    )
    .await
    .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(
        search.queries()[0].organization_ids,
        Some(vec!["org-a".to_owned()])
    );
}

#[rstest]
#[case::platform_admin(vec!["platform_admin"])]
#[case::platform_viewer(vec!["platform_viewer"])]
#[tokio::test]
async fn admin_and_viewer_bypass_scope(#[case] roles: Vec<&str>) {
    let settings = FakeSettings::flag(true);
    let users = FakeUsers::failing(UserMode::NoDatabase);
    let teams = FakeTeams::failing(TeamMode::NoDatabase);
    let search = FakeSearch::rows(vec![filtered_user("u1", None)]);
    let caller = principal(Some("caller"), None, &roles);
    let found = run(
        (&settings, &users, &teams, &search),
        &caller,
        &default_params(),
    )
    .await
    .unwrap();
    assert_eq!(found.len(), 1);
    assert!(users.calls().is_empty());
    assert_eq!(search.queries()[0].organization_ids, None);
}

#[tokio::test]
async fn any_membership_role_scopes_all_orgs() {
    let settings = FakeSettings::flag(true);
    let users = FakeUsers::found(user_in(&["org-a", "org-b", "org-a"]));
    let teams = FakeTeams::failing(TeamMode::NoDatabase);
    let search = FakeSearch::rows(Vec::new());
    let caller = principal(Some("caller"), None, &[]);
    run(
        (&settings, &users, &teams, &search),
        &caller,
        &SearchParams::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        search.queries()[0].organization_ids,
        Some(vec![
            "org-a".to_owned(),
            "org-b".to_owned(),
            "org-a".to_owned()
        ])
    );
}

#[tokio::test]
async fn memberships_precede_query_team() {
    let settings = FakeSettings::flag(true);
    let users = FakeUsers::found(user_in(&["org-a"]));
    let teams = FakeTeams::failing(TeamMode::HttpError);
    let search = FakeSearch::rows(Vec::new());
    let caller = principal(Some("caller"), None, &[]);
    let params = params_with_team("team-9");
    run((&settings, &users, &teams, &search), &caller, &params)
        .await
        .unwrap();
    assert!(teams.calls().is_empty());
    assert_eq!(
        search.queries()[0].organization_ids,
        Some(vec!["org-a".to_owned()])
    );
}

#[rstest]
#[case::not_found(UserMode::NotFound)]
#[case::missing_value(UserMode::MissingValue)]
#[tokio::test]
async fn user_value_error_falls_back_to_team(#[case] mode: UserMode) {
    let settings = FakeSettings::flag(true);
    let users = FakeUsers::failing(mode);
    let teams = FakeTeams::teams(vec![team_row("team-1", Some("org-t"), &["caller"])]);
    let search = FakeSearch::rows(Vec::new());
    let caller = principal(Some("caller"), None, &[]);
    let params = params_with_team("team-1");
    run((&settings, &users, &teams, &search), &caller, &params)
        .await
        .unwrap();
    assert_eq!(
        search.queries()[0].organization_ids,
        Some(vec!["org-t".to_owned()])
    );
}

#[rstest]
#[case::unavailable(UserMode::Unavailable)]
#[case::no_database(UserMode::NoDatabase)]
#[tokio::test]
async fn other_user_error_propagates(#[case] mode: UserMode) {
    let settings = FakeSettings::flag(true);
    let users = FakeUsers::failing(mode);
    let teams = FakeTeams::teams(vec![team_row("team-1", Some("org-t"), &["caller"])]);
    let search = FakeSearch::rows(Vec::new());
    let caller = principal(Some("caller"), None, &[]);
    let params = params_with_team("team-1");
    let error = run((&settings, &users, &teams, &search), &caller, &params)
        .await
        .unwrap_err();
    assert!(matches!(error, UserSearchError::User(_)));
    assert!(search.queries().is_empty());
    assert!(teams.calls().is_empty());
}

#[tokio::test]
async fn query_team_before_key_team() {
    let settings = FakeSettings::flag(true);
    let users = FakeUsers::found(user_in(&[]));
    let teams = FakeTeams::teams(vec![
        team_row("query-team", Some("org-q"), &["caller"]),
        team_row("key-team", Some("org-k"), &["caller"]),
    ]);
    let search = FakeSearch::rows(Vec::new());
    let caller = principal(Some("caller"), Some("key-team"), &[]);
    let params = params_with_team("query-team");
    run((&settings, &users, &teams, &search), &caller, &params)
        .await
        .unwrap();
    assert_eq!(teams.calls(), vec!["query-team".to_owned()]);
    assert_eq!(
        search.queries()[0].organization_ids,
        Some(vec!["org-q".to_owned()])
    );
}

#[tokio::test]
async fn empty_query_team_uses_key_team() {
    let settings = FakeSettings::flag(true);
    let users = FakeUsers::found(user_in(&[]));
    let teams = FakeTeams::teams(vec![team_row("key-team", Some("org-k"), &["caller"])]);
    let search = FakeSearch::rows(Vec::new());
    let caller = principal(Some("caller"), Some("key-team"), &[]);
    let params = params_with_team("");
    run((&settings, &users, &teams, &search), &caller, &params)
        .await
        .unwrap();
    assert_eq!(teams.calls(), vec!["key-team".to_owned()]);
    assert_eq!(
        search.queries()[0].organization_ids,
        Some(vec!["org-k".to_owned()])
    );
}

#[rstest]
#[case::no_identity(
    FakeUsers::found(user_in(&[])),
    FakeTeams::failing(TeamMode::NoDatabase),
    default_params(),
    "scope_user_search_to_org is enabled. Only proxy admins, organization admins, or team admins can search users.",
)]
#[case::team_not_found(
    FakeUsers::found(user_in(&[])),
    FakeTeams::failing(TeamMode::HttpError),
    params_with_team("gone"),
    "scope_user_search_to_org is enabled but team 'gone' was not found.",
)]
#[case::team_admin_required(
    FakeUsers::found(user_in(&[])),
    FakeTeams::teams(vec![team_row("team-1", Some("org-t"), &["someone-else"])]),
    params_with_team("team-1"),
    "scope_user_search_to_org is enabled. You must be an admin of this team to search users.",
)]
#[case::team_without_organization(
    FakeUsers::found(user_in(&[])),
    FakeTeams::teams(vec![team_row("team-1", None, &["caller"])]),
    params_with_team("team-1"),
    "scope_user_search_to_org is enabled and this team is not part of an organization. Contact your proxy admin to adjust this setting.",
)]
#[tokio::test]
async fn four_exact_scope_forbidden_details(
    #[case] users: FakeUsers,
    #[case] teams: FakeTeams,
    #[case] params: SearchParams,
    #[case] message: &str,
) {
    let settings = FakeSettings::flag(true);
    let search = FakeSearch::rows(Vec::new());
    let caller = principal(Some("caller"), None, &[]);
    let error = run((&settings, &users, &teams, &search), &caller, &params)
        .await
        .unwrap_err();
    assert!(matches!(error, UserSearchError::Scope(_)));
    let response = answer(Err(error));
    assert_eq!(response.status, 403);
    assert_eq!(
        response.body,
        SearchBody::DetailError {
            detail: DetailError {
                error: message.to_owned(),
            },
        }
    );
}

#[tokio::test]
async fn team_http_error_maps_to_not_found() {
    let settings = FakeSettings::flag(true);
    let users = FakeUsers::found(user_in(&[]));
    let search = FakeSearch::rows(Vec::new());
    let caller = principal(Some("caller"), None, &[]);
    let params = params_with_team("gone");
    let http = FakeTeams::failing(TeamMode::HttpError);
    let not_found_error = run((&settings, &users, &http, &search), &caller, &params)
        .await
        .unwrap_err();
    assert!(matches!(
        not_found_error,
        UserSearchError::Scope(ScopeRejection::TeamNotFound { .. })
    ));
    assert_eq!(
        not_found_error.to_string(),
        "scope_user_search_to_org is enabled but team 'gone' was not found."
    );
    let no_database = FakeTeams::failing(TeamMode::NoDatabase);
    let lookup_error = run((&settings, &users, &no_database, &search), &caller, &params)
        .await
        .unwrap_err();
    assert!(matches!(
        lookup_error,
        UserSearchError::Team(TeamLookupError::NoDatabase)
    ));
}

#[tokio::test]
async fn missing_database_before_scope() {
    let settings = FakeSettings::flag(true);
    let users = FakeUsers::failing(UserMode::NoDatabase);
    let teams = FakeTeams::failing(TeamMode::NoDatabase);
    let search = FakeSearch::rows(Vec::new());
    let deps = SearchDeps {
        database_connected: false,
        settings: &settings,
        users: &users,
        teams: &teams,
        search: &search,
    };
    let caller = principal(Some("caller"), None, &[]);
    let error = ui_search(&deps, &caller, &SearchParams::default())
        .await
        .unwrap_err();
    assert!(matches!(error, UserSearchError::DatabaseNotConnected));
    assert_eq!(settings.calls(), 0);
    assert!(search.queries().is_empty());
}

#[tokio::test]
async fn no_match_empty_array() {
    let settings = FakeSettings::flag(false);
    let users = FakeUsers::found(user_in(&[]));
    let teams = FakeTeams::failing(TeamMode::NoDatabase);
    let search = FakeSearch::rows(Vec::new());
    let caller = principal(Some("caller"), None, &[]);
    let found = run(
        (&settings, &users, &teams, &search),
        &caller,
        &SearchParams::default(),
    )
    .await
    .unwrap();
    let response = answer(Ok(found));
    assert_eq!(response.status, 200);
    assert_eq!(
        serde_json::to_value(response.body).unwrap(),
        serde_json::json!([])
    );
}

#[tokio::test]
async fn contains_insensitive_and_combined_or() {
    let params = filtered_params("Ab", "cd", Some("xy"));
    let query = UserQuery::from_params(&params, None);
    let mut params_sql = Vec::new();
    let predicate = query.predicate_sql(&mut params_sql);
    let mut expected_params = Vec::new();
    let term = UserSearchTerm {
        user_id: Some(InsensitiveContains {
            contains: "Ab".to_owned(),
            mode: MatchMode::Insensitive,
        }),
        user_email: Some(InsensitiveContains {
            contains: "cd".to_owned(),
            mode: MatchMode::Insensitive,
        }),
    };
    let term_sql = user_term_sql(&term, &mut expected_params);
    let search_where = user_search_where(Some("xy"));
    let search_sql = search_where
        .as_ref()
        .map(|search| user_search_sql(search, &mut expected_params))
        .unwrap();
    assert_eq!(predicate, format!("{term_sql} AND {search_sql}"));
    assert_eq!(params_sql, expected_params);
    assert!(search_sql.starts_with('('));
    assert!(search_sql.contains(" OR "));
    assert!(search_sql.matches("%xy%").count() >= 2);
    let empty = filtered_params("", "", None);
    let empty_query = UserQuery::from_params(&empty, None);
    assert_eq!(empty_query.user_id, None);
    assert_eq!(empty_query.user_email, None);
    assert!(empty_query.predicate_sql(&mut Vec::new()).is_empty());
}

#[rstest]
#[case::first_page(1_i64, 1_i64, 0_i64, 1_i64)]
#[case::hundred(2_i64, 100_i64, 100_i64, 100_i64)]
#[case::fifty(3_i64, 50_i64, 100_i64, 50_i64)]
#[tokio::test]
async fn page_defaults_bounds_and_offset(
    #[case] page: i64,
    #[case] page_size: i64,
    #[case] skip: i64,
    #[case] take: i64,
) {
    let default = UserQuery::from_params(&default_params(), None);
    assert_eq!((default.skip, default.take), (0, 50));
    let query = UserQuery::from_params(&params_for(page, page_size), None);
    assert_eq!((query.skip, query.take), (skip, take));
    let rendered = query.rendered_sql();
    assert!(rendered.sql.ends_with("OFFSET $1 LIMIT $2"));
    assert_eq!(
        rendered.params,
        vec![SqlValue::BigInt(skip), SqlValue::BigInt(take)]
    );
}

#[tokio::test]
async fn created_desc_without_tiebreaker() {
    let query = UserQuery::from_params(&SearchParams::default(), None);
    let rendered = query.rendered_sql();
    assert!(rendered.sql.contains("ORDER BY \"created_at\" DESC OFFSET"));
    assert!(!rendered.sql.contains("DESC,"));
    assert_eq!(rendered.sql.matches("ORDER BY").count(), 1);
    assert!(!rendered.sql.to_ascii_lowercase().contains("count("));
    assert!(
        rendered
            .sql
            .starts_with("SELECT \"user_id\", \"user_email\" FROM \"LiteLLM_UserTable\"")
    );
}

#[tokio::test]
async fn response_only_id_and_nullable_email() {
    assert_eq!(
        serde_json::to_string(&filtered_user("u1", None)).unwrap(),
        r#"{"user_id":"u1","user_email":null}"#
    );
    assert_eq!(
        serde_json::to_string(&filtered_user("u2", Some("u2@example.com"))).unwrap(),
        r#"{"user_id":"u2","user_email":"u2@example.com"}"#
    );
    assert_eq!(
        serde_json::to_string(&vec![filtered_user("u1", None)]).unwrap(),
        r#"[{"user_id":"u1","user_email":null}]"#
    );
}

#[tokio::test]
async fn outage_chain_503() {
    search_outage_is_transient().await;
    user_outage_is_transient().await;
    settings_outage_is_transient().await;
}

fn transient_outage_body() -> SearchBody {
    SearchBody::Proxy {
        error: ProxyError {
            message: TRANSIENT_MESSAGE.to_owned(),
            error_type: "no_db_connection",
            param: "None",
            code: "503",
        },
    }
}

enum OutageCase {
    Search,
    User,
    Settings,
}

async fn assert_transient((settings, users, teams, search): Fakes<'_>, case: &OutageCase) {
    let caller = principal(Some("caller"), None, &[]);
    let error = run(
        (settings, users, teams, search),
        &caller,
        &SearchParams::default(),
    )
    .await
    .unwrap_err();
    match case {
        OutageCase::Search => assert!(matches!(error, UserSearchError::Search(_))),
        OutageCase::User => assert!(matches!(error, UserSearchError::User(_))),
        OutageCase::Settings => assert!(matches!(error, UserSearchError::Settings(_))),
    }
    let response = answer(Err(error));
    assert_eq!(response.status, 503);
    assert_eq!(response.body, transient_outage_body());
}

async fn search_outage_is_transient() {
    let settings = FakeSettings::flag(false);
    let users = FakeUsers::found(user_in(&[]));
    let teams = FakeTeams::failing(TeamMode::NoDatabase);
    let search = FakeSearch::failing(SearchMode::Unavailable);
    assert_transient((&settings, &users, &teams, &search), &OutageCase::Search).await;
}

async fn user_outage_is_transient() {
    let settings = FakeSettings::flag(true);
    let users = FakeUsers::failing(UserMode::Unavailable);
    let teams = FakeTeams::failing(TeamMode::NoDatabase);
    let search = FakeSearch::rows(Vec::new());
    assert_transient((&settings, &users, &teams, &search), &OutageCase::User).await;
}

async fn settings_outage_is_transient() {
    let settings = FakeSettings::failure(SettingsMode::Outage);
    let users = FakeUsers::found(user_in(&[]));
    let teams = FakeTeams::failing(TeamMode::NoDatabase);
    let search = FakeSearch::rows(Vec::new());
    assert_transient((&settings, &users, &teams, &search), &OutageCase::Settings).await;
}

#[tokio::test]
async fn other_exception_500() {
    let settings = FakeSettings::flag(false);
    let users = FakeUsers::found(user_in(&[]));
    let teams = FakeTeams::failing(TeamMode::NoDatabase);
    let caller = principal(Some("caller"), None, &[]);
    let search = FakeSearch::failing(SearchMode::Other);
    let error = run(
        (&settings, &users, &teams, &search),
        &caller,
        &SearchParams::default(),
    )
    .await
    .unwrap_err();
    let response = answer(Err(error));
    assert_eq!(response.status, 500);
    assert_eq!(
        response.body,
        SearchBody::Detail {
            detail: "Error searching users: create returned no model".to_owned(),
        }
    );
}

#[tokio::test]
async fn stored_settings_failure_is_500() {
    let settings = FakeSettings::failure(SettingsMode::StoredFailure);
    let users = FakeUsers::found(user_in(&[]));
    let teams = FakeTeams::failing(TeamMode::NoDatabase);
    let caller = principal(Some("caller"), None, &[]);
    let error = run(
        (&settings, &users, &teams, &FakeSearch::rows(Vec::new())),
        &caller,
        &default_params(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, UserSearchError::Settings(_)));
    let response = answer(Err(error));
    assert_eq!(response.status, 500);
    assert!(matches!(
        response.body,
        SearchBody::Detail { detail } if detail.starts_with("Error searching users: ")
    ));
}

#[rstest]
#[case::string(JsonValue::String("maybe".to_owned()))]
#[case::array(JsonValue::Array(Vec::new()))]
#[tokio::test]
async fn non_boolean_scope_setting_is_500(#[case] value: JsonValue) {
    let settings =
        FakeSettings::value(once(("scope_user_search_to_org".to_owned(), value)).collect());
    let users = FakeUsers::found(user_in(&[]));
    let teams = FakeTeams::failing(TeamMode::NoDatabase);
    let caller = principal(Some("caller"), None, &[]);
    let error = run(
        (&settings, &users, &teams, &FakeSearch::rows(Vec::new())),
        &caller,
        &default_params(),
    )
    .await
    .unwrap_err();
    let response = answer(Err(error));
    assert_eq!(response.status, 500);
    assert_eq!(
        response.body,
        SearchBody::Detail {
            detail: "Error searching users: scope_user_search_to_org must be a boolean".to_owned(),
        }
    );
}

#[test]
fn class_name_marks_database_failures() {
    assert_eq!(
        class_name(&UserSearchError::Search(DbError::CreateNull)),
        "DBAPIError"
    );
    assert_eq!(
        class_name(&UserSearchError::from(ScopeRejection::OnlyAdmins)),
        "Exception"
    );
}

#[test]
fn backend_outage_needs_transport_or_a_marked_server_message() {
    assert!(backend_marks_outage(true, None));
    assert!(backend_marks_outage(
        false,
        Some("cached plan must not change result type")
    ));
    assert!(backend_marks_outage(false, Some("connection refused")));
    assert!(!backend_marks_outage(false, None));
    assert!(!backend_marks_outage(
        false,
        Some("syntax error at or near \"x\"")
    ));
}

#[tokio::test]
async fn permanent_fault_uses_the_deployment_message() {
    let permanent = DatabaseFault {
        error_type: ErrorType::Prisma,
        message: String::from("syntax error at or near \"x\""),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    };
    let settings = FakeSettings::flag(true);
    let users = FakeUsers::failing(UserMode::UnavailableFault(permanent));
    let teams = FakeTeams::failing(TeamMode::NoDatabase);
    let caller = principal(Some("caller"), None, &[]);
    let error = run(
        (&settings, &users, &teams, &FakeSearch::rows(Vec::new())),
        &caller,
        &SearchParams::default(),
    )
    .await
    .unwrap_err();
    let response = answer(Err(error));
    assert_eq!(response.status, 503);
    assert_eq!(
        response.body,
        SearchBody::Proxy {
            error: ProxyError {
                message: "Service Unavailable, the authentication database reported a Prisma fault, which is not a transient outage and will not clear by retrying. The proxy deployment needs attention.".to_owned(),
                error_type: "no_db_connection",
                param: "None",
                code: "503",
            },
        }
    );
}

#[tokio::test]
async fn scope_user_lookup_without_a_source_is_no_database() {
    let users = LookupScopeUsers { lookup: None };
    let error = users.get_user("someone").await.unwrap_err();
    assert!(matches!(error, UserLookupError::NoDatabase));
}

#[tokio::test]
async fn scope_team_lookup_without_a_source_is_no_database() {
    let teams = LookupScopeTeams { lookup: None };
    let error = teams.get_team("someone").await.unwrap_err();
    assert!(matches!(error, TeamLookupError::NoDatabase));
}

#[test]
fn scope_user_keeps_every_membership_in_order() {
    let row = user_table_with_memberships("caller", &["org-a", "org-b", "org-a"]);
    assert_eq!(
        scope_user(row),
        ScopeUser {
            memberships: vec![
                ScopeMembership {
                    organization_id: String::from("org-a"),
                },
                ScopeMembership {
                    organization_id: String::from("org-b"),
                },
                ScopeMembership {
                    organization_id: String::from("org-a"),
                },
            ],
        }
    );
    let bare = user_table_with_memberships("caller", &[]);
    assert_eq!(
        scope_user(bare),
        ScopeUser {
            memberships: Vec::new(),
        }
    );
}

#[test]
fn one_filter_still_renders_the_user_term() {
    let query = UserQuery::from_params(&params_with_user_id("Ab"), None);
    let mut params_sql = Vec::new();
    let predicate = query.predicate_sql(&mut params_sql);
    let mut expected_params = Vec::new();
    let term = UserSearchTerm {
        user_id: Some(InsensitiveContains {
            contains: String::from("Ab"),
            mode: MatchMode::Insensitive,
        }),
        user_email: None,
    };
    assert_eq!(predicate, user_term_sql(&term, &mut expected_params));
    assert_eq!(params_sql, expected_params);
}

async fn seed_two_organizations(harness: &postgres_support::Harness) {
    harness.seed_user("bob", Some("bob@example.com")).await;
    harness.seed_user("carol", None).await;
    harness.seed_user("dave", None).await;
    harness.seed_membership("bob", "org-a").await;
    harness.seed_membership("carol", "org-b").await;
}

#[tokio::test]
async fn postgres_stored_flag_scopes_org_members() {
    let harness = postgres_support::Harness::open().await;
    seed_two_organizations(&harness).await;
    harness.set_scope_flag(true).await;
    let store = harness.store();
    let ui_cache = cache();
    let availability = Availability::default();
    let repository = DatabaseUiSettingsRepository {
        store: &store,
        availability: &availability,
    };
    let settings = CachedScopeSettings {
        cache: &ui_cache,
        repository: Some(&repository),
    };
    let users = FakeUsers::found(user_in(&["org-a"]));
    let teams = FakeTeams::failing(TeamMode::NoDatabase);
    let search = PostgresScopeSearch {
        store: Some(&store),
    };
    let deps = SearchDeps {
        database_connected: true,
        settings: &settings,
        users: &users,
        teams: &teams,
        search: &search,
    };
    let found = ui_search(
        &deps,
        &principal(Some("alice"), None, &[]),
        &SearchParams::default(),
    )
    .await
    .unwrap();
    harness.close().await;
    assert_eq!(found, vec![filtered_user("bob", Some("bob@example.com"))]);
}

async fn seed_two_members(harness: &postgres_support::Harness) {
    harness.seed_user("bob", None).await;
    harness.seed_user("carol", None).await;
    harness.seed_membership("bob", "org-a").await;
    harness.seed_membership("carol", "org-b").await;
}

async fn cache_truthy_scope_flag(ui_cache: &DualCache<LocalMemoryOps>) {
    ui_cache
        .async_set_cache(
            UI_SETTINGS_CACHE_KEY,
            &decision_object(&settings_with_flag(true)),
            CacheOptions::default(),
        )
        .await;
}

#[tokio::test]
async fn postgres_cached_truthy_flag_wins_over_stored_row() {
    let harness = postgres_support::Harness::open().await;
    seed_two_members(&harness).await;
    harness.set_scope_flag(false).await;
    let store = harness.store();
    let ui_cache = cache();
    cache_truthy_scope_flag(&ui_cache).await;
    let availability = Availability::default();
    let repository = DatabaseUiSettingsRepository {
        store: &store,
        availability: &availability,
    };
    let settings = CachedScopeSettings {
        cache: &ui_cache,
        repository: Some(&repository),
    };
    let users = FakeUsers::found(user_in(&["org-a"]));
    let teams = FakeTeams::failing(TeamMode::NoDatabase);
    let search = PostgresScopeSearch {
        store: Some(&store),
    };
    let deps = SearchDeps {
        database_connected: true,
        settings: &settings,
        users: &users,
        teams: &teams,
        search: &search,
    };
    let found = ui_search(
        &deps,
        &principal(Some("alice"), None, &[]),
        &SearchParams::default(),
    )
    .await
    .unwrap();
    harness.close().await;
    assert_eq!(found, vec![filtered_user("bob", None)]);
}

#[tokio::test]
async fn postgres_page_offset_and_created_desc() {
    let harness = postgres_support::Harness::open().await;
    harness.seed_user_at("u1", "2024-01-01").await;
    harness.seed_user_at("u2", "2024-01-02").await;
    harness.seed_user_at("u3", "2024-01-03").await;
    harness.seed_user_at("u4", "2024-01-04").await;
    let store = harness.store();
    let ui_cache = cache();
    let availability = Availability::default();
    let repository = DatabaseUiSettingsRepository {
        store: &store,
        availability: &availability,
    };
    let settings = CachedScopeSettings {
        cache: &ui_cache,
        repository: Some(&repository),
    };
    let users = FakeUsers::found(user_in(&[]));
    let teams = FakeTeams::failing(TeamMode::NoDatabase);
    let search = PostgresScopeSearch {
        store: Some(&store),
    };
    let deps = SearchDeps {
        database_connected: true,
        settings: &settings,
        users: &users,
        teams: &teams,
        search: &search,
    };
    let params = params_for(2_i64, 2_i64);
    let found = ui_search(&deps, &principal(Some("caller"), None, &[]), &params)
        .await
        .unwrap();
    harness.close().await;
    let ids: Vec<String> = found.into_iter().map(|user| user.user_id).collect();
    assert_eq!(ids, vec!["u2".to_owned(), "u1".to_owned()]);
}

fn cache() -> DualCache<LocalMemoryOps> {
    let memory = LocalMemoryOps::new(1024, Arc::new(|| 0.0_f64)).unwrap();
    DualCache::new(
        Arc::new(memory),
        None,
        DualCacheSettings::from_environment(&BTreeMap::<String, String>::new()),
    )
}
