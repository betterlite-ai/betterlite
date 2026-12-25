#![cfg(test)]

use betterlite_db::budget_permission_rows::JsonData;
use rstest::rstest;
use std::fs;
use std::path::PathBuf;

use super::query::decode_user_list_query;
use super::sort::order_sql;

#[test]
fn query_defaults() {
    let query = decode_user_list_query(b"").unwrap();
    assert_eq!((query.page, query.page_size), (1, 25));
    assert_eq!(query.sort_order, "asc");
    assert_eq!(query.role, None);
    assert_eq!(query.user_ids, None);
    assert_eq!(query.sso_user_ids, None);
    assert_eq!(query.user_email, None);
    assert_eq!(query.search, None);
    assert_eq!(query.team, None);
    assert_eq!(query.sort_by, None);
    assert_eq!(query.organization_ids, None);
}

#[rstest]
#[case::page_zero(b"page=0", "greater_than_equal")]
#[case::page_negative(b"page=-1", "greater_than_equal")]
#[case::size_zero(b"page_size=0", "greater_than_equal")]
#[case::size_over(b"page_size=101", "less_than_equal")]
#[case::page_text(b"page=no", "int_parsing")]
#[case::size_text(b"page_size=no", "int_parsing")]
fn page_bounds_422(#[case] raw: &[u8], #[case] kind: &str) {
    let error = decode_user_list_query(raw).unwrap_err();
    assert_eq!(error.detail[0].kind, kind);
}

#[test]
fn unknown_query_ignored() {
    assert_eq!(
        decode_user_list_query(b"unknown=1").unwrap(),
        decode_user_list_query(b"").unwrap()
    );
}

#[test]
fn sso_selector_spelling() {
    let query =
        decode_user_list_query(b"sso_ids=wrong&sso_user_ids=one%2Ctwo&sso_user_ids=last+id")
            .unwrap();
    assert_eq!(query.sso_user_ids.as_deref(), Some("last id"));
}

#[test]
fn default_sort_ignores_order() {
    assert_eq!(order_sql(None, "invalid").unwrap(), "\"created_at\" DESC");
}

#[rstest]
#[case::id("user_id")]
#[case::email("user_email")]
#[case::created("created_at")]
#[case::spend("spend")]
#[case::alias("user_alias")]
#[case::role("user_role")]
fn sort_columns_and_case(#[case] column: &str) {
    assert_eq!(
        order_sql(Some(column), "ASC").unwrap(),
        format!("\"{column}\" ASC")
    );
    assert!(matches!(
        order_sql(Some(&column.to_uppercase()), "asc").unwrap_err(),
        UserListError::SortColumn
    ));
}

#[test]
fn sort_order_case_not_whitespace() {
    assert_eq!(order_sql(Some("spend"), "DeSc").unwrap(), "\"spend\" DESC");
    assert!(matches!(
        order_sql(Some("spend"), " desc").unwrap_err(),
        UserListError::SortOrder
    ));
    assert!(matches!(
        order_sql(Some("spend"), "desc ").unwrap_err(),
        UserListError::SortOrder
    ));
}

#[test]
fn sort_column_error_first() {
    assert_eq!(
        order_sql(Some(""), "").unwrap_err().to_string(),
        "Invalid sort column. Must be one of: user_id, user_email, created_at, spend, user_alias, user_role"
    );
}

use self::fixtures::{InvalidRow, Lookup, Store, caller, memberships, user};
use super::error::UserListError;
use super::filter::predicate;
use super::list_users;
use super::projection::{UserTableWithKeyCount, project};
use super::scope::organization_scope;
use std::sync::Mutex;
mod fixtures;

#[rstest]
#[case::admin_view_unrestricted("platform_admin")]
#[case::viewer_view_unrestricted("platform_viewer")]
#[tokio::test]
async fn admin_view_unrestricted(#[case] role: &str) {
    let result = organization_scope(&caller(role, None), Some(" , org-b ,"), None)
        .await
        .unwrap();
    assert_eq!(result.as_deref(), Some(" , org-b ,"));
}

#[rstest]
#[case::org_scope_default(None, "org-a,org-b,org-a")]
#[case::duplicate_org_memberships(Some(""), "org-a,org-b,org-a")]
#[case::requested_org_intersection(Some("org-b,other,org-b"), "org-b")]
#[tokio::test]
async fn organization_scoping(#[case] requested: Option<&str>, #[case] expected: &str) {
    let source = memberships(&[
        ("org-a", "org_admin"),
        ("other", "internal_user"),
        ("org-b", "org_admin"),
        ("org-a", "org_admin"),
    ]);
    assert_eq!(
        organization_scope(
            &caller("org_admin", Some("caller")),
            requested,
            Some(&source)
        )
        .await
        .unwrap()
        .as_deref(),
        Some(expected)
    );
}

#[rstest]
#[case::membership_role_required(memberships(&[("org-a", "internal_user")]))]
#[case::membership_case_sensitive(memberships(&[("org-a", "ORG_ADMIN")]))]
#[case::no_memberships(memberships(&[]))]
#[case::missing_row(Lookup::Found(None))]
#[case::caller_missing_value_error_403(Lookup::Missing)]
#[tokio::test]
async fn membership_role_required(#[case] source: Lookup) {
    let result =
        organization_scope(&caller("org_admin", Some("caller")), None, Some(&source)).await;
    assert!(matches!(result, Err(UserListError::Forbidden)));
}

#[test]
fn handler_error_envelope() {
    assert_eq!(UserListError::Forbidden.http_status(), Some(403));
    assert_eq!(UserListError::Organization.http_status(), Some(403));
    assert_eq!(UserListError::NoDatabase.http_status(), Some(500));
    assert_eq!(UserListError::SortColumn.http_status(), Some(400));
    assert_eq!(UserListError::SortOrder.http_status(), Some(400));
}

#[tokio::test]
async fn caller_missing_value_error_403() {
    assert!(matches!(
        organization_scope(&caller("org_admin", None), None, Some(&Lookup::Failure)).await,
        Err(UserListError::Forbidden)
    ));
}

#[tokio::test]
async fn lookup_failure_500() {
    let result = organization_scope(
        &caller("org_admin", Some("caller")),
        None,
        Some(&Lookup::Failure),
    )
    .await
    .unwrap_err();
    assert!(matches!(result, UserListError::Lookup(_)));
    assert_eq!(result.http_status(), None);
}

#[rstest]
#[case::requested_blanks_forbidden(" , ")]
#[case::unrelated("other")]
#[tokio::test]
async fn requested_blanks_forbidden(#[case] requested: &str) {
    assert!(matches!(
        organization_scope(
            &caller("org_admin", Some("caller")),
            Some(requested),
            Some(&memberships(&[("org-a", "org_admin")]))
        )
        .await,
        Err(UserListError::Organization)
    ));
}

#[tokio::test]
async fn empty_org_id_filter_gap() {
    let mut query = decode_user_list_query(b"").unwrap();
    query.organization_ids = organization_scope(
        &caller("org_admin", Some("caller")),
        None,
        Some(&memberships(&[("", "org_admin")])),
    )
    .await
    .unwrap();
    assert_eq!(query.organization_ids.as_deref(), Some(""));
    assert_eq!(predicate(&query, &mut Vec::new()), "TRUE");
}

#[tokio::test]
async fn database_before_scope() {
    let result = list_users(
        None,
        Some(&Lookup::Failure),
        &caller("team_member", None),
        decode_user_list_query(b"sort_by=bad").unwrap(),
    )
    .await
    .unwrap_err();
    assert!(matches!(result, UserListError::NoDatabase));
}

#[tokio::test]
async fn page_count_then_keys() {
    let store = Store {
        rows: vec![user("alice"), user("bob")],
        total: 26,
        calls: Mutex::new(Vec::new()),
    };
    let response = list_users(
        Some(&store),
        None,
        &caller("platform_admin", None),
        decode_user_list_query(b"page=2").unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        *store.calls.lock().unwrap(),
        [
            "page:None:\"created_at\" DESC",
            "count:None",
            "key:alice",
            "key:bob"
        ]
    );
    assert_eq!(
        (
            response.total,
            response.page,
            response.page_size,
            response.total_pages
        ),
        (26, 2, 25, 2)
    );
    assert_eq!(
        (response.users[0].key_count, response.users[1].key_count),
        (3, 4)
    );
}

#[tokio::test]
async fn duplicate_key_count_reads() {
    let store = Store {
        rows: vec![user(""), user("alice"), user("alice")],
        total: 3,
        calls: Mutex::new(Vec::new()),
    };
    let response = list_users(
        Some(&store),
        None,
        &caller("platform_admin", None),
        decode_user_list_query(b"").unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        *store.calls.lock().unwrap(),
        [
            "page:None:\"created_at\" DESC",
            "count:None",
            "key:",
            "key:alice",
            "key:alice"
        ]
    );
    assert_eq!(
        response
            .users
            .iter()
            .map(|entry| entry.key_count)
            .collect::<Vec<_>>(),
        [3, 5, 5]
    );
}

#[rstest]
#[case::empty_page_no_key_queries(0, 0)]
#[case::total_pages_empty_and_out_of_range(25, 1)]
#[case::partial_last_page(26, 2)]
#[tokio::test]
async fn total_pages_empty_and_out_of_range(#[case] total: i64, #[case] pages: i64) {
    let store = Store {
        rows: Vec::new(),
        total,
        calls: Mutex::new(Vec::new()),
    };
    let response = list_users(
        Some(&store),
        None,
        &caller("platform_admin", None),
        decode_user_list_query(b"page=99").unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        (
            response.total,
            response.page,
            response.page_size,
            response.total_pages
        ),
        (total, 99, 25, pages)
    );
    assert!(response.users.is_empty());
    assert_eq!(store.calls.lock().unwrap().len(), 2);
}

#[test]
fn key_count_default_zero() {
    let row: UserTableWithKeyCount = serde_json::from_str(r#"{"user_id":"a"}"#).unwrap();
    assert_eq!(row.key_count, 0);
}

#[test]
fn full_row_projection() {
    let decoded = serde_json::from_str(include_str!("tests/fixtures/full-user.json")).unwrap();
    let encoded = serde_json::to_string(&project(decoded, 7)).unwrap();
    let actual: JsonData = serde_json::from_str(&encoded).unwrap();
    let expected =
        serde_json::from_str(include_str!("tests/fixtures/full-user-expected.json")).unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn password_excluded_by_model() {
    let row = serde_json::from_str(r#"{"user_id":"a", "password":"secret"}"#).unwrap();
    assert!(
        serde_json::to_value(project(row, 2))
            .unwrap()
            .get("password")
            .is_none()
    );
}

#[test]
fn directory_metadata_redacted() {
    let row = serde_json::from_str(r#"{"user_id":"a", "metadata":{"scim_enterprise":1,"scim_roles":2,"scim_entitlements":3,"other":4}}"#).unwrap();
    let expected = serde_json::from_str(r#"{"other":4}"#).unwrap();
    assert_eq!(project(row, 0).user.metadata, Some(expected));
    assert_eq!(project(user("a"), 0).user.metadata, None);
}

#[tokio::test]
async fn invalid_row_error_envelope() {
    let error = list_users(
        Some(&InvalidRow),
        None,
        &caller("platform_admin", None),
        decode_user_list_query(b"").unwrap(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, UserListError::Row(_)));
    assert_eq!(error.http_status(), None);
}

#[rstest]
fn replays_the_user_list_query_corpus(#[files("fuzz/corpus/user_list_query/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    if let Ok(query) = decode_user_list_query(&bytes) {
        assert!(query.page >= 1);
        assert!((1..=100).contains(&query.page_size));
    }
}

use super::UserListStore as _;
use super::postgres::PostgresUserList;
use fixtures::postgres::{Database, RacingStore};

#[rstest]
#[case::role_unknown_empty_result("role=unknown", vec![])]
#[case::empty_role("role=", vec!["Alpha", "alpha-tail", "Beta"])]
#[case::exact_role("role=internal_user", vec!["Alpha", "alpha-tail"])]
#[case::single_id_contains_multiple_ids_exact("user_ids=ALPHA", vec!["Alpha", "alpha-tail"])]
#[case::multiple_exact("user_ids=ALPHA,Beta", vec!["Beta"])]
#[case::comma_only_ids_empty_in("user_ids=,,", vec![])]
#[case::email_empty_not_omitted("user_email=", vec!["Alpha", "Beta"])]
#[case::team_empty_not_omitted("team=", vec!["Alpha"])]
#[case::team_exact("team=team-b", vec!["alpha-tail"])]
#[case::sso_empty_in("sso_user_ids=", vec![])]
#[case::sso_exact("sso_user_ids=sso-b", vec!["alpha-tail"])]
#[case::admin_blank_org_filter_omitted("organization_ids=,,", vec!["Alpha", "alpha-tail", "Beta"])]
#[case::organization_membership("organization_ids=org-a", vec!["Alpha"])]
#[case::search_and_filters("search=example&role=internal_user&team=team-a", vec!["Alpha"])]
#[case::search_whitespace_and_wildcards("search=%20", vec![])]
#[case::search_wildcards("search=%25", vec!["Alpha", "alpha-tail", "Beta"])]
#[case::email_insensitive("user_email=ONE", vec!["Alpha"])]
#[case::second_page("page=2&page_size=1", vec!["alpha-tail"])]
#[case::trimmed_ids("user_ids=%20Alpha%20,%20Beta%20,,", vec!["Alpha", "Beta"])]
#[case::duplicate_ids_are_exact("user_ids=Alpha,Alpha", vec!["Alpha"])]
#[tokio::test]
async fn postgres_predicate_cases(#[case] raw: &str, #[case] expected: Vec<&str>) {
    let database = Database::open().await;
    database.seed().await;
    let repository = PostgresUserList {
        store: &database.store,
    };
    let query = decode_user_list_query(raw.as_bytes()).unwrap();
    let rows = repository
        .page(&query, "\"created_at\" DESC")
        .await
        .unwrap();
    let ids = rows
        .iter()
        .map(|row| row.user_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, expected);
    let total = repository.count(&query).await.unwrap();
    assert_eq!(
        total,
        if raw == "page=2&page_size=1" {
            3
        } else {
            i64::try_from(expected.len()).unwrap()
        }
    );
    assert_eq!(repository.key_count("Alpha").await.unwrap(), 4);
    database.close().await;
}

#[tokio::test]
async fn key_count_excludes_only_ui() {
    let database = Database::open().await;
    database.seed().await;
    let repository = PostgresUserList {
        store: &database.store,
    };
    assert_eq!(repository.key_count("Alpha").await.unwrap(), 4);
    assert_eq!(repository.key_count("Beta").await.unwrap(), 1);
    assert_eq!(repository.key_count("missing").await.unwrap(), 0);
    database.close().await;
}

#[rstest]
#[case::seconds(Some("2024-01-04T05:06:07"), r#"["2024-01-04T05:06:07Z","2024-01-04T05:06:07Z","2024-01-04T05:06:07Z","2024-01-04T05:06:07Z"]"#)]
#[case::milliseconds(Some("2024-01-04T05:06:07.123"), r#"["2024-01-04T05:06:07.123Z","2024-01-04T05:06:07.123Z","2024-01-04T05:06:07.123Z","2024-01-04T05:06:07.123Z"]"#)]
#[case::null(None, "[null,null,null,null]")]
#[tokio::test]
async fn postgres_timestamps_are_utc(#[case] stored: Option<&str>, #[case] expected: &str) {
    let database = Database::open().await;
    database.seed().await;
    let client = database.store.session().await.unwrap();
    client.execute(
        "UPDATE \"LiteLLM_UserTable\" SET \"created_at\" = $1::text::timestamp, \"updated_at\" = $1::text::timestamp, \"budget_reset_at\" = $1::text::timestamp, \"last_breach_check_at\" = $1::text::timestamp WHERE \"user_id\" = 'Alpha'",
        &[&stored],
    ).await.unwrap();
    drop(client);
    let repository = PostgresUserList {
        store: &database.store,
    };
    let query = decode_user_list_query(b"sso_user_ids=sso-a").unwrap();
    let rows = repository.page(&query, "\"user_id\" ASC").await.unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(
        serde_json::to_string(&(
            row.created_at,
            row.updated_at,
            row.budget_reset_at,
            row.last_breach_check_at,
        ))
        .unwrap(),
        expected
    );
    database.close().await;
}

#[tokio::test]
async fn postgres_read_order() {
    let database = Database::open().await;
    database.seed().await;
    let racing = RacingStore {
        inner: PostgresUserList {
            store: &database.store,
        },
        calls: Mutex::new(Vec::new()),
    };
    let response = list_users(
        Some(&racing),
        None,
        &caller("platform_admin", None),
        decode_user_list_query(b"page_size=2").unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        *racing.calls.lock().unwrap(),
        ["page", "count", "Alpha", "alpha-tail"]
    );
    assert_eq!(response.total, 4);
    assert_eq!(
        response
            .users
            .iter()
            .map(|row| row.key_count)
            .collect::<Vec<_>>(),
        [4, 1]
    );
    database.close().await;
}

#[tokio::test]
async fn separate_reads_can_race() {
    let store = Store {
        rows: vec![user("alice")],
        total: 0,
        calls: Mutex::new(Vec::new()),
    };
    let response = list_users(
        Some(&store),
        None,
        &caller("platform_admin", None),
        decode_user_list_query(b"").unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(response.users.len(), 1);
    assert_eq!((response.total, response.total_pages), (0, 0));
}

#[tokio::test]
async fn postgres_filter_queries() {
    let database = Database::open().await;
    database.seed().await;
    let repository = PostgresUserList {
        store: &database.store,
    };
    let query = decode_user_list_query(b"role=internal_user&user_ids=ALPHA&search=example&team=team-a&sso_user_ids=sso-a&organization_ids=org-a").unwrap();
    let result = list_users(
        Some(&repository),
        None,
        &caller("platform_admin", None),
        query,
    )
    .await
    .unwrap();
    assert_eq!(result.total, 1);
    assert_eq!(result.users.len(), 1);
    assert_eq!(result.users[0].user.user_id, "Alpha");
    assert_eq!(result.users[0].key_count, 4);
    database.close().await;
}

use super::scope::UserSource as _;
use betterlite_auth::auth_user_lookup::error::UserLookupError;

#[tokio::test]
async fn cached_lookup_and_no_upsert() {
    let cached = fixtures::lookup::lookup(Some(user("cached")));
    assert_eq!(
        cached.user("caller").await.unwrap().unwrap().user_id,
        "cached"
    );
    let absent = fixtures::lookup::lookup(None);
    assert!(matches!(
        absent.user("caller").await,
        Err(UserLookupError::NotFound(_))
    ));
}

#[rstest]
#[case::trimmed("page=%201%20&page_size=%2025%20", 1, 25)]
#[case::fraction("page=2.0&page_size=1_0", 2, 10)]
#[case::duplicates("page=0&page=3&page_size=100", 3, 100)]
#[case::minimum("page=1&page_size=1", 1, 1)]
fn query_integer_forms(#[case] raw: &str, #[case] page: i64, #[case] size: i64) {
    let parsed = decode_user_list_query(raw.as_bytes()).unwrap();
    assert_eq!((parsed.page, parsed.page_size), (page, size));
}

#[tokio::test]
async fn missing_lookup_source() {
    let error = organization_scope(&caller("org_admin", Some("caller")), None, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        UserListError::Lookup(UserLookupError::NoDatabase)
    ));
}
