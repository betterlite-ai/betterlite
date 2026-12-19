#![cfg(test)]

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, Request, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use super::directory::{get_group, get_user, list_groups, list_users};
use super::error::ScimDirectoryError;
use super::filter::{parse_scim_eq_filter, team_where_conditions};
use super::query::{SCIM_MAX_PAGE_SIZE, ScimListQuery, ScimListQueryError, decode_scim_list_query};
use super::route::{Directory, ScimDirectoryState, directory_read};
use super::routes as production_routes;
use super::rows::UserPredicate;
use super::rows::{team_record_failure, user_record_failure};
use crate::auth::auth_identity::AuthContext;
use crate::routes::tests::{empty_config, state_for};
use crate::scim_projections::error::ProjectionError;
use crate::scim_records::group::Group;
use crate::scim_records::list_response::ListResponse;
use crate::scim_records::user::User;
use betterlite_db::team_repository::decoder::TeamRecordError;
use betterlite_db::user_repository::projection::UserRecordError;

fn query(start_index: u64, count: u64, filter: Option<&str>) -> ScimListQuery {
    ScimListQuery {
        start_index,
        count,
        filter: filter.map(str::to_owned),
    }
}

fn routes(store: Option<Arc<PostgresStore>>) -> Router {
    use axum::routing::get;

    let users = Router::new()
        .route("/scim/v2/Users", get(directory_read))
        .route("/scim/v2/Users/{user_id}", get(directory_read))
        .with_state(ScimDirectoryState {
            store: store.clone(),
            directory: Directory::Users,
        });
    let groups = Router::new()
        .route("/scim/v2/Groups", get(directory_read))
        .route("/scim/v2/Groups/{group_id}", get(directory_read))
        .with_state(ScimDirectoryState {
            store,
            directory: Directory::Groups,
        });
    users.merge(groups)
}

#[tokio::test]
async fn scim_directory_reads_production_routes_are_mounted() {
    let state = state_for(&empty_config());
    let response = send(production_routes(&state), request("/scim/v2/Users")).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

fn decode(raw: &str) -> Result<ScimListQuery, ScimListQueryError> {
    decode_scim_list_query(raw.as_bytes())
}

fn user_ids(page: &ListResponse<User>) -> Vec<String> {
    page.resources
        .iter()
        .filter_map(|user| user.id.clone())
        .collect()
}

fn group_ids(page: &ListResponse<Group>) -> Vec<String> {
    page.resources
        .iter()
        .filter_map(|group| group.id.clone())
        .collect()
}

fn member_pairs(group: &Group) -> Vec<(&str, Option<&str>)> {
    group
        .members
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|member| (member.value.as_str(), member.display.as_deref()))
        .collect()
}

fn json(text: &str) -> JsonData {
    serde_json::from_str(text).unwrap()
}

fn walk<'value>(value: &'value JsonData, path: &[&str]) -> &'value JsonData {
    let mut current = value;
    for name in path {
        let JsonData::Object(fields) = current else {
            panic!("{name} read from a non-object");
        };
        current = fields
            .get(*name)
            .unwrap_or_else(|| panic!("{name} is missing"));
    }
    current
}

fn items(value: &JsonData) -> &[JsonData] {
    let JsonData::Array(values) = value else {
        panic!("the value is not a JSON array");
    };
    values
}

fn text_of(value: &JsonData) -> &str {
    let JsonData::String(text) = value else {
        panic!("the value is not JSON text");
    };
    text
}

const TABLES: &str = r#"
CREATE TABLE "LiteLLM_UserTable" (
    user_id TEXT PRIMARY KEY,
    user_alias TEXT,
    user_email TEXT,
    teams TEXT[] NOT NULL DEFAULT '{}',
    metadata JSONB,
    created_at TIMESTAMP(3),
    updated_at TIMESTAMP(3)
);
CREATE TABLE "LiteLLM_TeamTable" (
    team_id TEXT PRIMARY KEY,
    team_alias TEXT,
    members_with_roles JSONB NOT NULL DEFAULT '[]',
    created_at TIMESTAMP(3),
    updated_at TIMESTAMP(3)
);
"#;

const ROWS: &str = r#"
INSERT INTO "LiteLLM_UserTable" (user_id, user_alias, user_email, teams, created_at, updated_at) VALUES
    ('u_new', 'Ann', 'ann@example.com', ARRAY['t_new'], '2026-01-03 00:00:00', '2026-01-03 00:00:01'),
    ('u_mid', 'Bob', 'bob@example.com', '{}', '2026-01-02 00:00:00', NULL),
    ('legacy-user', NULL, NULL, '{}', '2026-01-01 00:00:00', NULL),
    ('u_upper', 'Cid', 'ANN@example.com', '{}', '2026-01-04 00:00:00', NULL),
    ('u_null', NULL, NULL, '{}', NULL, NULL);
INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias, members_with_roles, created_at, updated_at) VALUES
    ('t_new', 'alpha', '[{"user_id":"u_new","role":"admin"},{"user_id":"ghost","role":"user"}]', '2026-02-03 00:00:00', NULL),
    ('t_dup', 'alpha', '[{"user_id":"u_mid","role":"user"}]', '2026-02-02 00:00:00', NULL),
    ('t_case', 'Alpha', '[]', '2026-02-04 00:00:00', NULL),
    ('t_old', 'Beta', '[]', '2026-02-01 00:00:00', NULL);
"#;

const DENSE_ROWS: &str = r#"
INSERT INTO "LiteLLM_UserTable" (user_id, created_at)
    SELECT 'dense-' || n, TIMESTAMP '2026-01-01 00:00:00' + make_interval(mins => n)
    FROM generate_series(1, 101) AS n;
"#;

const NULL_ALIAS_ROWS: &str = r#"
INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias, members_with_roles, created_at, updated_at)
    VALUES ('t_null', NULL, '[]', NULL, NULL);
"#;

async fn provision(statements: Vec<String>) -> (PostgresFixture, Pool) {
    let url = std::env::var("POSTGRES_TEST_URL")
        .ok()
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(1).build().unwrap();
    (fixture, pool)
}

async fn database() -> (PostgresFixture, Pool) {
    provision(vec![format!("{TABLES}{ROWS}")]).await
}

async fn dense_database() -> (PostgresFixture, Pool) {
    provision(vec![format!("{TABLES}{DENSE_ROWS}")]).await
}

async fn null_alias_database() -> (PostgresFixture, Pool) {
    provision(vec![format!("{TABLES}{ROWS}{NULL_ALIAS_ROWS}")]).await
}

fn store(pool: &Pool) -> PostgresStore {
    PostgresStore {
        pool: Some(pool.clone()),
    }
}

async fn close(fixture: PostgresFixture, pool: Pool) {
    pool.close();
    fixture.close_async().await.unwrap();
}

fn request(uri: &str) -> Request<Body> {
    Request::builder().uri(uri).body(Body::empty()).unwrap()
}

fn caller() -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::ServiceAccount,
            subject: "scim-directory-tests".to_owned(),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: Vec::new(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey::default(),
        },
    }
}

fn authorized(uri: &str) -> Request<Body> {
    let mut request = request(uri);
    request.extensions_mut().insert(caller());
    request
}

async fn send(application: Router, request: Request<Body>) -> Response {
    application.oneshot(request).await.unwrap()
}

async fn response_json(response: Response) -> JsonData {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn every_user(store: &PostgresStore, filter: &str) -> Vec<String> {
    let page = list_users(store, &query(1, 100, Some(filter)))
        .await
        .unwrap();
    assert_eq!(page.total_results, 5);
    user_ids(&page)
}

async fn every_group(store: &PostgresStore, filter: &str) -> Vec<String> {
    let page = list_groups(store, &query(1, 100, Some(filter)))
        .await
        .unwrap();
    assert_eq!(page.total_results, 4);
    group_ids(&page)
}

#[test]
fn scim_directory_reads_absent_query_is_the_first_default_page() {
    let decoded = decode("").unwrap();
    assert_eq!(decoded, query(1, 10, None));
    assert_eq!(decoded.window(), (0, 10));
}

#[test]
fn scim_directory_reads_last_duplicate_value_wins() {
    assert_eq!(decode("startIndex=3&startIndex=5").unwrap().start_index, 5);
    assert_eq!(
        decode("filter=a&filter=b").unwrap().filter.as_deref(),
        Some("b")
    );
}

#[test]
fn scim_directory_reads_empty_filter_stays_present() {
    assert_eq!(decode("filter=").unwrap().filter.as_deref(), Some(""));
}

#[test]
fn scim_directory_reads_filter_decodes_form_escapes() {
    let decoded = decode("filter=userName+eq+%22a%26b%22").unwrap();
    assert_eq!(decoded.filter.as_deref(), Some("userName eq \"a&b\""));
}

#[rstest]
#[case::plain("startIndex=4", Ok(4))]
#[case::leading_zero("startIndex=04", Ok(4))]
#[case::plus_sign("startIndex=%2B4", Ok(4))]
#[case::surrounding_space("startIndex=%204%20", Ok(4))]
#[case::single_underscores("startIndex=1_0", Ok(10))]
#[case::leading_underscore("startIndex=_1", Err(ScimListQueryError::StartIndexType))]
#[case::trailing_underscore("startIndex=1_", Err(ScimListQueryError::StartIndexType))]
#[case::double_underscore("startIndex=1__0", Err(ScimListQueryError::StartIndexType))]
#[case::empty("startIndex=", Err(ScimListQueryError::StartIndexType))]
#[case::zero_fraction("startIndex=1.0", Ok(1))]
#[case::zero_fraction_digits("startIndex=1.00", Ok(1))]
#[case::nonzero_fraction("startIndex=1.5", Err(ScimListQueryError::StartIndexType))]
#[case::trailing_point("startIndex=1.", Err(ScimListQueryError::StartIndexType))]
#[case::leading_point("startIndex=.0", Err(ScimListQueryError::StartIndexType))]
#[case::underscore_fraction("startIndex=1.0_0", Err(ScimListQueryError::StartIndexType))]
#[case::file_separator("startIndex=%1C4", Err(ScimListQueryError::StartIndexType))]
#[case::non_breaking_space("startIndex=%C2%A04%C2%A0", Ok(4))]
#[case::text("startIndex=abc", Err(ScimListQueryError::StartIndexType))]
#[case::zero("startIndex=0", Err(ScimListQueryError::StartIndexRange))]
#[case::negative("startIndex=-1", Err(ScimListQueryError::StartIndexRange))]
#[case::huge("startIndex=99999999999999999999999", Ok(u64::MAX))]
fn scim_directory_reads_start_index_is_a_query_integer(
    #[case] raw: &str,
    #[case] expected: Result<u64, ScimListQueryError>,
) {
    assert_eq!(decode(raw).map(|decoded| decoded.start_index), expected);
}

#[rstest]
#[case::absent("", Ok(10))]
#[case::zero("count=0", Ok(0))]
#[case::negative_zero("count=-0", Ok(0))]
#[case::negative("count=-1", Err(ScimListQueryError::CountRange))]
#[case::text("count=abc", Err(ScimListQueryError::CountType))]
#[case::fraction("count=2.5", Err(ScimListQueryError::CountType))]
#[case::zero_fraction("count=2.0", Ok(2))]
#[case::over_the_cap("count=250", Ok(250))]
fn scim_directory_reads_count_is_a_query_integer(
    #[case] raw: &str,
    #[case] expected: Result<u64, ScimListQueryError>,
) {
    assert_eq!(decode(raw).map(|decoded| decoded.count), expected);
}

#[test]
fn scim_directory_reads_window_skips_and_caps() {
    assert_eq!(decode("startIndex=3&count=250").unwrap().window(), (2, 100));
    assert_eq!(decode("startIndex=1&count=50").unwrap().window(), (0, 50));
    assert_eq!(decode("count=0").unwrap().window(), (0, 0));
    assert_eq!(
        decode("startIndex=99999999999999999999999")
            .unwrap()
            .window(),
        (i64::MAX, 10)
    );
    assert_eq!(SCIM_MAX_PAGE_SIZE, 100);
}

#[rstest]
#[case::start_index_type(
    "startIndex=abc",
    "startIndex",
    "int_parsing",
    "Input should be a valid integer, unable to parse string as an integer"
)]
#[case::start_index_range(
    "startIndex=0",
    "startIndex",
    "greater_than_equal",
    "Input should be greater than or equal to 1"
)]
#[case::count_type(
    "count=abc",
    "count",
    "int_parsing",
    "Input should be a valid integer, unable to parse string as an integer"
)]
#[case::count_range(
    "count=-1",
    "count",
    "greater_than_equal",
    "Input should be greater than or equal to 0"
)]
fn scim_directory_reads_query_errors_name_their_field(
    #[case] raw: &str,
    #[case] field: &str,
    #[case] issue_type: &str,
    #[case] message: &str,
) {
    let error = decode(raw).err().unwrap();
    assert_eq!(error.field(), field);
    assert_eq!(error.issue_type(), issue_type);
    assert_eq!(error.message(), message);
}

#[rstest]
#[case::quoted("userName eq \"bjensen\"", Some(("username", "bjensen")))]
#[case::spaced_and_case_insensitive("  UserName   EQ   'bjensen'  ", Some(("username", "bjensen")))]
#[case::dotted_attribute("emails.value eq \"a@b.co\"", Some(("emails.value", "a@b.co")))]
#[case::underscore_attribute("user_name eq x", Some(("user_name", "x")))]
#[case::unquoted("userName eq bjensen", Some(("username", "bjensen")))]
#[case::repeated_first_character("userName eq xax", Some(("username", "xax")))]
#[case::unmatched_double_quote("userName eq \"bjensen", Some(("username", "\"bjensen")))]
#[case::unmatched_single_quote("userName eq 'bjensen", Some(("username", "'bjensen")))]
#[case::text_after_the_quote("userName eq \"a\" c", Some(("username", "\"a\" c")))]
#[case::trailing_space("userName eq \"x\"   ", Some(("username", "x")))]
#[case::final_newline("userName eq x\n", Some(("username", "x")))]
#[case::two_final_newlines("userName eq x\n\n", Some(("username", "x")))]
#[case::newline_in_unquoted("userName eq a\nb", None)]
#[case::newline_in_quotes("userName eq \"a\nb\"", None)]
#[case::carriage_return("userName eq a\rb", Some(("username", "a\rb")))]
#[case::empty_quotes("userName eq \"\"", Some(("username", "")))]
#[case::empty_single_quotes("userName eq ''", Some(("username", "")))]
#[case::nothing_after_the_operator("userName eq ", Some(("username", "")))]
#[case::tab_after_the_operator("userName eq\t", Some(("username", "")))]
#[case::no_value_at_all("userName eq", None)]
#[case::two_spaces_after_the_operator("userName eq  \"x\"", Some(("username", "x")))]
#[case::two_quotes_then_text("userName eq \"\"x", Some(("username", "\"\"x")))]
#[case::one_double_quote("userName eq x\"", Some(("username", "x\"")))]
#[case::mixed_quotes("userName eq \"x'", Some(("username", "\"x'")))]
#[case::leading_colon(": eq x", None)]
#[case::digit_attribute("1ate eq x", Some(("1ate", "x")))]
#[case::dot_attribute(". eq x", Some((".", "x")))]
#[case::trailing_dot_attribute("userName. eq x", Some(("username.", "x")))]
#[case::no_space_before_the_operator("userNameeq x", None)]
#[case::not_an_equality("userName ne x", None)]
#[case::unicode_attribute("üserName eq x", Some(("üsername", "x")))]
#[case::combining_mark("user\u{301}Name eq x", None)]
#[case::leading_control_space("\u{1c}userName eq x", Some(("username", "x")))]
#[case::control_space_after_the_operator("userName eq \u{1c}abc", Some(("username", "abc")))]
#[case::control_space_at_the_end("userName eq abc\u{1c}", Some(("username", "abc")))]
#[case::control_space_inside("userName eq abc\u{1c}def", Some(("username", "abc\u{1c}def")))]
#[case::non_breaking_space("userName eq\u{a0}x", Some(("username", "x")))]
#[case::zero_width_space_is_text("userName eq x\u{200b}", Some(("username", "x\u{200b}")))]
#[case::group_attribute("displayName eq \"alpha\"", Some(("displayname", "alpha")))]
fn scim_directory_reads_eq_filter_grammar(
    #[case] filter: &str,
    #[case] expected: Option<(&str, &str)>,
) {
    let parsed = parse_scim_eq_filter(filter);
    let pair = parsed
        .as_ref()
        .map(|parsed| (parsed.attribute.as_str(), parsed.value.as_str()));
    assert_eq!(pair, expected);
}

#[rstest]
#[case::absent(None, None)]
#[case::empty(Some(""), None)]
#[case::without_the_substring(Some("userName eq alpha"), None)]
#[case::case_sensitive_substring(Some("displayName EQ alpha"), None)]
#[case::plain(Some("displayName eq alpha"), Some("alpha"))]
#[case::double_quoted(Some("displayName eq \"alpha\""), Some("alpha"))]
#[case::single_quoted(Some("displayName eq 'alpha'"), Some("alpha"))]
#[case::trailing_space_kept(Some("displayName eq alpha "), Some("alpha "))]
#[case::leading_text_dropped(Some("  displayName eq alpha"), Some("alpha"))]
#[case::first_occurrence(Some("displayName eq alpha displayName eq beta"), Some("alpha "))]
#[case::second_space_kept(Some("displayName eq  alpha"), Some(" alpha"))]
#[case::prefix_before_the_substring(Some("xdisplayName eq \"a\""), Some("a"))]
fn scim_directory_reads_group_conditions(
    #[case] filter: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let conditions = team_where_conditions(filter).unwrap();
    assert_eq!(conditions.team_alias.as_deref(), expected);
}

#[rstest]
#[case::no_separator("displayName eq")]
#[case::separator_without_value_space("displayName eqX")]
#[case::substring_inside_another_word("xdisplayName eq")]
fn scim_directory_reads_group_filter_split_failures(#[case] filter: &str) {
    let error = team_where_conditions(Some(filter)).err().unwrap();
    assert!(matches!(error, ScimDirectoryError::GroupFilterSplit));
    assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error.to_string(), "list index out of range");
}

#[tokio::test]
async fn scim_directory_reads_users_are_newest_first_with_nulls_first() {
    let (fixture, pool) = database().await;
    let store = store(&pool);
    let page = list_users(&store, &query(1, 100, None)).await.unwrap();
    assert_eq!(page.total_results, 5);
    assert_eq!(page.start_index, 1);
    assert_eq!(page.items_per_page, 5);
    assert_eq!(
        user_ids(&page),
        ["u_null", "u_upper", "u_new", "u_mid", "legacy-user"]
    );
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_page_skips_the_newest_rows() {
    let (fixture, pool) = database().await;
    let store = store(&pool);
    let page = list_users(&store, &query(2, 2, None)).await.unwrap();
    assert_eq!(page.total_results, 5);
    assert_eq!(page.start_index, 2);
    assert_eq!(page.items_per_page, 2);
    assert_eq!(user_ids(&page), ["u_upper", "u_new"]);
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_zero_count_keeps_the_total() {
    let (fixture, pool) = database().await;
    let store = store(&pool);
    let page = list_users(&store, &query(1, 0, None)).await.unwrap();
    assert_eq!(page.total_results, 5);
    assert_eq!(page.items_per_page, 0);
    assert!(page.resources.is_empty());
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_count_is_capped_at_the_scim_page_size() {
    let (fixture, pool) = dense_database().await;
    let store = store(&pool);
    let first = list_users(&store, &query(1, 1000, None)).await.unwrap();
    assert_eq!(first.total_results, 101);
    assert_eq!(first.items_per_page, 100);
    assert_eq!(
        first.resources.first().and_then(|user| user.id.as_deref()),
        Some("dense-101")
    );
    let last = list_users(&store, &query(101, 50, None)).await.unwrap();
    assert_eq!(last.total_results, 101);
    assert_eq!(last.items_per_page, 1);
    assert_eq!(
        last.resources.first().and_then(|user| user.id.as_deref()),
        Some("dense-1")
    );
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_user_name_filter_matches_the_email_or_the_id() {
    let (fixture, pool) = database().await;
    let store = store(&pool);
    let by_email = list_users(
        &store,
        &query(1, 100, Some("userName eq \"ann@example.com\"")),
    )
    .await
    .unwrap();
    assert_eq!(by_email.total_results, 1);
    assert_eq!(user_ids(&by_email), ["u_new"]);
    let by_id = list_users(&store, &query(1, 100, Some("userName eq \"legacy-user\"")))
        .await
        .unwrap();
    assert_eq!(by_id.total_results, 1);
    assert_eq!(user_ids(&by_id), ["legacy-user"]);
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_emails_value_filter_matches_only_the_email() {
    let (fixture, pool) = database().await;
    let store = store(&pool);
    let by_email = list_users(
        &store,
        &query(1, 100, Some("emails.value eq \"ann@example.com\"")),
    )
    .await
    .unwrap();
    assert_eq!(user_ids(&by_email), ["u_new"]);
    let by_id = list_users(
        &store,
        &query(1, 100, Some("emails.value eq \"legacy-user\"")),
    )
    .await
    .unwrap();
    assert_eq!(by_id.total_results, 0);
    assert!(by_id.resources.is_empty());
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_user_filter_value_is_case_sensitive() {
    let (fixture, pool) = database().await;
    let store = store(&pool);
    let upper = list_users(
        &store,
        &query(1, 100, Some("userName eq \"ANN@example.com\"")),
    )
    .await
    .unwrap();
    assert_eq!(user_ids(&upper), ["u_upper"]);
    let mixed = list_users(
        &store,
        &query(1, 100, Some("userName eq \"ann@EXAMPLE.com\"")),
    )
    .await
    .unwrap();
    assert_eq!(mixed.total_results, 0);
    assert!(mixed.resources.is_empty());
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_unsupported_user_filters_leave_the_directory_whole() {
    let (fixture, pool) = database().await;
    let store = store(&pool);
    let all = ["u_null", "u_upper", "u_new", "u_mid", "legacy-user"];
    assert_eq!(
        every_user(&store, "displayName eq \"ann@example.com\"").await,
        all
    );
    assert_eq!(
        every_user(&store, "userName ne \"ann@example.com\"").await,
        all
    );
    assert_eq!(every_user(&store, "userName eq").await, all);
    assert_eq!(
        every_user(&store, "userNameeq \"ann@example.com\"").await,
        all
    );
    assert_eq!(every_user(&store, "").await, all);
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_user_resource_keeps_the_projected_email() {
    let (fixture, pool) = database().await;
    let store = store(&pool);
    let page = list_users(
        &store,
        &query(1, 100, Some("userName eq \"ann@example.com\"")),
    )
    .await
    .unwrap();
    let user = json(&serde_json::to_string(&page.resources[0]).unwrap());
    assert_eq!(text_of(walk(&user, &["userName"])), "ann@example.com");
    assert_eq!(
        text_of(walk(&items(walk(&user, &["emails"]))[0], &["value"])),
        "ann@example.com"
    );
    assert_eq!(
        text_of(walk(&user, &["meta", "created"])),
        "2026-01-03T00:00:00+00:00"
    );
    assert_eq!(
        text_of(walk(&user, &["meta", "lastModified"])),
        "2026-01-03T00:00:01+00:00"
    );
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_group_filter_matches_the_exact_alias() {
    let (fixture, pool) = database().await;
    let store = store(&pool);
    let page = list_groups(&store, &query(1, 100, Some("displayName eq \"alpha\"")))
        .await
        .unwrap();
    assert_eq!(page.total_results, 2);
    assert_eq!(page.items_per_page, 2);
    assert_eq!(group_ids(&page), ["t_new", "t_dup"]);
    let names: Vec<&str> = page
        .resources
        .iter()
        .map(|group| group.display_name.as_str())
        .collect();
    assert_eq!(names, ["alpha", "alpha"]);
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_group_filter_is_case_sensitive_and_keeps_spaces() {
    let (fixture, pool) = database().await;
    let store = store(&pool);
    let upper = list_groups(&store, &query(1, 100, Some("displayName eq Alpha")))
        .await
        .unwrap();
    assert_eq!(group_ids(&upper), ["t_case"]);
    let other = list_groups(&store, &query(1, 100, Some("displayName eq ALPHA")))
        .await
        .unwrap();
    assert_eq!(other.total_results, 0);
    assert!(other.resources.is_empty());
    let padded = list_groups(&store, &query(1, 100, Some("displayName eq alpha ")))
        .await
        .unwrap();
    assert_eq!(padded.total_results, 0);
    assert!(padded.resources.is_empty());
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_unsupported_group_filters_leave_the_directory_whole() {
    let (fixture, pool) = database().await;
    let store = store(&pool);
    let all = ["t_case", "t_new", "t_dup", "t_old"];
    assert_eq!(every_group(&store, "userName eq alpha").await, all);
    assert_eq!(every_group(&store, "displayName EQ alpha").await, all);
    assert_eq!(every_group(&store, "").await, all);
    assert_eq!(every_group(&store, "displayName ne alpha").await, all);
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_group_list_resolves_the_roster_and_skips_deleted_users() {
    let (fixture, pool) = database().await;
    let store = store(&pool);
    let page = list_groups(&store, &query(1, 10, Some("displayName eq alpha")))
        .await
        .unwrap();
    assert_eq!(
        member_pairs(&page.resources[0]),
        [("u_new", Some("ann@example.com"))]
    );
    assert_eq!(
        member_pairs(&page.resources[1]),
        [("u_mid", Some("bob@example.com"))]
    );
    let group = json(&serde_json::to_string(&page.resources[1]).unwrap());
    assert_eq!(text_of(walk(&group, &["displayName"])), "alpha");
    assert_eq!(
        text_of(walk(&group, &["meta", "created"])),
        "2026-02-02T00:00:00+00:00"
    );
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_single_group_keeps_stale_member_references() {
    let (fixture, pool) = database().await;
    let store = store(&pool);
    let group = get_group(&store, "t_new").await.unwrap();
    assert_eq!(group.display_name, "alpha");
    assert_eq!(
        member_pairs(&group),
        [("u_new", Some("u_new")), ("ghost", Some("ghost"))]
    );
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_group_without_an_alias_is_a_server_error() {
    let (fixture, pool) = null_alias_database().await;
    let error = get_group(&store(&pool), "t_null").await.err().unwrap();
    assert!(matches!(
        error,
        ScimDirectoryError::Projection(ProjectionError::GroupDisplayName)
    ));
    assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error.to_string(),
        "a team without team_alias has no SCIM displayName"
    );
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_missing_resources_are_not_found() {
    let (fixture, pool) = database().await;
    let store = store(&pool);
    let user = get_user(&store, "nope").await.err().unwrap();
    assert!(matches!(
        user,
        ScimDirectoryError::Projection(ProjectionError::UserNotFound { .. })
    ));
    assert_eq!(user.status_code(), StatusCode::NOT_FOUND);
    assert_eq!(user.to_string(), "User not found with ID: nope");
    let group = get_group(&store, "nope").await.err().unwrap();
    assert!(matches!(
        group,
        ScimDirectoryError::Projection(ProjectionError::GroupNotFound { .. })
    ));
    assert_eq!(group.status_code(), StatusCode::NOT_FOUND);
    assert_eq!(group.to_string(), "Group not found with ID: nope");
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_every_read_without_a_database_is_a_server_error() {
    let missing = PostgresStore { pool: None };
    let list = query(1, 10, None);
    let users = list_users(&missing, &list).await.err().unwrap();
    assert!(matches!(
        users,
        ScimDirectoryError::Projection(ProjectionError::NoDatabase)
    ));
    assert_eq!(users.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(users.to_string(), "No database connected");
    let groups = list_groups(&missing, &list).await.err().unwrap();
    assert!(matches!(
        groups,
        ScimDirectoryError::Projection(ProjectionError::NoDatabase)
    ));
    let user = get_user(&missing, "u_new").await.err().unwrap();
    assert!(matches!(
        user,
        ScimDirectoryError::Projection(ProjectionError::NoDatabase)
    ));
    let group = get_group(&missing, "t_new").await.err().unwrap();
    assert!(matches!(
        group,
        ScimDirectoryError::Projection(ProjectionError::NoDatabase)
    ));
}

#[tokio::test]
async fn scim_directory_reads_database_query_errors_keep_the_database_error() {
    let (fixture, pool) = provision(Vec::new()).await;
    let error = super::rows::users_page(&store(&pool), &UserPredicate::Unfiltered, 0, 10)
        .await
        .err()
        .unwrap();
    assert!(matches!(error, ProjectionError::Database { .. }));
    close(fixture, pool).await;
}

#[rstest]
#[case::users("/scim/v2/Users")]
#[case::user("/scim/v2/Users/u_new")]
#[case::groups("/scim/v2/Groups")]
#[case::group("/scim/v2/Groups/t_new")]
#[tokio::test]
async fn scim_directory_reads_every_route_requires_a_key(#[case] uri: &str) {
    let response = send(routes(None), request(uri)).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response_json(response).await,
        json(
            r#"{"error":{"message":"the API key is not valid","type":"auth_error","param":"None","code":"401"}}"#
        )
    );
}

#[rstest]
#[case::start_index_range(
    "/scim/v2/Users?startIndex=0",
    r#"{"detail":[{"type":"greater_than_equal","loc":["query","startIndex"],"msg":"Input should be greater than or equal to 1"}]}"#
)]
#[case::count_range(
    "/scim/v2/Groups?count=-1",
    r#"{"detail":[{"type":"greater_than_equal","loc":["query","count"],"msg":"Input should be greater than or equal to 0"}]}"#
)]
#[case::count_type(
    "/scim/v2/Users?count=abc",
    r#"{"detail":[{"type":"int_parsing","loc":["query","count"],"msg":"Input should be a valid integer, unable to parse string as an integer"}]}"#
)]
#[case::start_index_type(
    "/scim/v2/Groups?startIndex=abc",
    r#"{"detail":[{"type":"int_parsing","loc":["query","startIndex"],"msg":"Input should be a valid integer, unable to parse string as an integer"}]}"#
)]
#[tokio::test]
async fn scim_directory_reads_invalid_pages_are_validation_details(
    #[case] uri: &str,
    #[case] expected: &str,
) {
    let response = send(routes(None), authorized(uri)).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response_json(response).await, json(expected));
}

#[rstest]
#[case::users("/scim/v2/Users")]
#[case::user("/scim/v2/Users/u_new")]
#[case::groups("/scim/v2/Groups")]
#[case::group("/scim/v2/Groups/t_new")]
#[tokio::test]
async fn scim_directory_reads_routes_without_a_database_report_it(#[case] uri: &str) {
    let response = send(routes(None), authorized(uri)).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response_json(response).await,
        json(
            r#"{"error":{"message":"No database connected","type":"internal_server_error","param":null,"code":"500"}}"#
        )
    );
}

#[tokio::test]
async fn scim_directory_reads_users_route_serves_a_scim_page() {
    let (fixture, pool) = database().await;
    let application = routes(Some(Arc::new(store(&pool))));
    let response = send(application, authorized("/scim/v2/Users?count=1")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(CONTENT_TYPE),
        Some(&HeaderValue::from_static("application/scim+json"))
    );
    let body = response_json(response).await;
    assert_eq!(walk(&body, &["totalResults"]), &json("5"));
    assert_eq!(walk(&body, &["startIndex"]), &json("1"));
    assert_eq!(walk(&body, &["itemsPerPage"]), &json("1"));
    assert_eq!(
        walk(&items(walk(&body, &["Resources"]))[0], &["id"]),
        &json("\"u_null\"")
    );
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_users_route_defaults_without_a_query() {
    let (fixture, pool) = database().await;
    let application = routes(Some(Arc::new(store(&pool))));
    let response = send(application, authorized("/scim/v2/Users")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(walk(&body, &["totalResults"]), &json("5"));
    assert_eq!(walk(&body, &["startIndex"]), &json("1"));
    assert_eq!(walk(&body, &["itemsPerPage"]), &json("5"));
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_group_route_serves_scim_json() {
    let (fixture, pool) = database().await;
    let application = routes(Some(Arc::new(store(&pool))));
    let response = send(application, authorized("/scim/v2/Groups/t_new")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(CONTENT_TYPE),
        Some(&HeaderValue::from_static("application/scim+json"))
    );
    let body = response_json(response).await;
    assert_eq!(walk(&body, &["displayName"]), &json("\"alpha\""));
    let members = items(walk(&body, &["members"]));
    assert_eq!(members.len(), 2);
    assert_eq!(walk(&members[1], &["display"]), &json("\"ghost\""));
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_user_route_reports_a_missing_id() {
    let (fixture, pool) = database().await;
    let application = routes(Some(Arc::new(store(&pool))));
    let response = send(application, authorized("/scim/v2/Users/nope")).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response_json(response).await,
        json(
            r#"{"error":{"message":"User not found with ID: nope","type":"internal_server_error","param":null,"code":"404"}}"#
        )
    );
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_groups_route_reports_a_split_filter() {
    let (fixture, pool) = database().await;
    let application = routes(Some(Arc::new(store(&pool))));
    let response = send(
        application,
        authorized("/scim/v2/Groups?filter=displayName+eq"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response_json(response).await,
        json(
            r#"{"error":{"message":"list index out of range","type":"internal_server_error","param":null,"code":"500"}}"#
        )
    );
    close(fixture, pool).await;
}

#[tokio::test]
async fn scim_directory_reads_group_route_reports_a_missing_alias() {
    let (fixture, pool) = null_alias_database().await;
    let application = routes(Some(Arc::new(store(&pool))));
    let response = send(application, authorized("/scim/v2/Groups/t_null")).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response_json(response).await,
        json(
            r#"{"error":{"message":"a team without team_alias has no SCIM displayName","type":"internal_server_error","param":null,"code":"500"}}"#
        )
    );
    close(fixture, pool).await;
}

#[rstest]
fn replays_the_scim_list_query_corpus(#[files("fuzz/corpus/scim_list_query/*")] path: PathBuf) {
    let bytes = fs::read(&path).unwrap();
    let decoded = decode_scim_list_query(&bytes)
        .unwrap_or_else(|error| panic!("{} is not a list query: {error}", path.display()));
    assert!(decoded.start_index >= 1);
    let (offset, limit) = decoded.window();
    assert_eq!(
        offset,
        i64::try_from(decoded.start_index.saturating_sub(1)).unwrap_or(i64::MAX)
    );
    assert_eq!(
        limit,
        i64::try_from(decoded.count.min(SCIM_MAX_PAGE_SIZE)).unwrap_or(i64::MAX)
    );
    assert!((0..=100).contains(&limit));
}

#[test]
fn scim_directory_reads_user_row_errors_keep_the_user_decoder_context() {
    let error = user_record_failure(UserRecordError::NotAnObject);
    assert_eq!(error.to_string(), "the user lookup failed");
}

#[test]
fn scim_directory_reads_team_row_errors_keep_the_team_decoder_context() {
    let error = team_record_failure(TeamRecordError::NotAnObject);
    assert_eq!(error.to_string(), "the team lookup failed");
}
