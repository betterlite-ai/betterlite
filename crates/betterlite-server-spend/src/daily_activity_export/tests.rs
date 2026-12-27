#![cfg(test)]

mod http;
mod logs;
mod support;
mod team;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::{Bytes, to_bytes};
use axum::http::header::ALLOW;
use axum::http::{Method, StatusCode};
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::daily_activity_contracts::{ExportRow, ExportType};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::proxy_helpers::checks::ProxyCheckError;
use futures_util::StreamExt as _;
use futures_util::stream;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::task::yield_now;

use crate::daily_activity_common::error::DailyActivityScopeError;
use crate::daily_activity_entities::query::EntityQueryParams;
use crate::daily_activity_entities::resolvers::{
    AGENT_RESOLVER, CUSTOMER_RESOLVER, ORGANIZATION_RESOLVER, TAG_RESOLVER,
};
use crate::daily_activity_entities::testing::user_lookup;
use crate::daily_activity_scopes::resolvers::{
    Entity, EntityScopeResolver, TEAM_RESOLVER, USER_RESOLVER,
};

use super::csv;
use super::error::ExportError;
use super::filename;
use super::query;
use super::route::{ExportRepositorySource, ExportState, export_routes};
use super::stream::{ExportFailure, ExportRowStream, chunks};
use super::testing::ScriptedRepository;
use super::wire;
use super::{EXPORT_MAX_ROWS, FileFormat};

use self::http::{collect_chunks, get, header, send};
use self::logs::capture_logs;
use self::support::CountingRepository;

const HEADER_LINE: &str = "date,entity_id,entity_alias,api_key,key_alias,user_id,user_email,model,spend,flat_cost,prompt_tokens,completion_tokens,api_requests,successful_requests,failed_requests,cache_read_input_tokens,cache_creation_input_tokens\r\n";

const SAMPLE_CSV: &str = "2024-01-01,alice,Alice,sk-1,,alice,,gpt-4o,-0.5,2.75,10,5,1,1,0,0,0\r\n";

const SAMPLE_JSON: &str = r#"{"date":"2024-01-01","entity_id":"alice","entity_alias":"Alice","api_key":"sk-1","key_alias":null,"user_id":"alice","user_email":null,"model":"gpt-4o","spend":-0.5,"flat_cost":2.75,"prompt_tokens":10,"completion_tokens":5,"api_requests":1,"successful_requests":1,"failed_requests":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}"#;

const USER_EXPORT: &str = "/user/daily/activity/export?start_date=2024-01-01&end_date=2024-01-02";

fn resolvers() -> [EntityScopeResolver; 6] {
    [
        USER_RESOLVER,
        TEAM_RESOLVER,
        TAG_RESOLVER,
        ORGANIZATION_RESOLVER,
        CUSTOMER_RESOLVER,
        AGENT_RESOLVER,
    ]
}

fn users() -> Arc<UserLookup> {
    Arc::new(user_lookup().expect("the user lookup"))
}

fn no_pool_stores() -> RoutedStores {
    RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }))
}

fn connected(rows: Vec<Result<ExportRow, ExportFailure>>) -> ExportState {
    ExportState {
        database: Some(no_pool_stores()),
        users: users(),
        repository: ExportRepositorySource::Scripted(Arc::new(ScriptedRepository::new(rows))),
    }
}

fn disconnected() -> ExportState {
    ExportState {
        database: None,
        users: users(),
        repository: ExportRepositorySource::Database,
    }
}

fn app(state: ExportState) -> Router {
    resolvers()
        .into_iter()
        .fold(Router::new(), |router, resolver| {
            router.merge(export_routes(resolver))
        })
        .with_state(state)
}

fn caller(role: &str, user_id: Option<&str>) -> AuthContext {
    let mut fields = BTreeMap::new();
    fields.insert("user_role".to_owned(), JsonData::String(role.to_owned()));
    if let Some(id) = user_id {
        fields.insert("user_id".to_owned(), JsonData::String(id.to_owned()));
    }
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the test key");
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"test","roles":[],"auth_method":"api_key"}"#,
    )
    .expect("the test principal");
    principal.source_key = SourceKey(Some(key));
    AuthContext { principal }
}

fn admin() -> AuthContext {
    caller("proxy_admin", Some("admin"))
}

fn internal_user(user_id: Option<&str>) -> AuthContext {
    caller("internal_user", user_id)
}

fn sample_row(date: &str) -> ExportRow {
    ExportRow {
        date: date.to_owned(),
        entity_id: "alice".to_owned(),
        entity_alias: Some("Alice".to_owned()),
        api_key: Some("sk-1".to_owned()),
        key_alias: None,
        user_id: Some("alice".to_owned()),
        user_email: None,
        model: Some("gpt-4o".to_owned()),
        spend: Decimal::new(-5, 1),
        flat_cost: Decimal::new(275, 2),
        prompt_tokens: 10,
        completion_tokens: 5,
        api_requests: 1,
        successful_requests: 1,
        failed_requests: 0,
        cache_read_input_tokens: 0,
        cache_creation_input_tokens: 0,
    }
}

fn rows_stream(rows: Vec<Result<ExportRow, ExportFailure>>) -> ExportRowStream {
    Box::pin(stream::iter(rows))
}

// Every prefix of the six resolvers routes the GET to the export handler; the entity query runs first.
#[rstest]
#[case::user(USER_RESOLVER, "/user")]
#[case::team(TEAM_RESOLVER, "/team")]
#[case::tag(TAG_RESOLVER, "/tag")]
#[case::organization(ORGANIZATION_RESOLVER, "/organization")]
#[case::customer(CUSTOMER_RESOLVER, "/customer")]
#[case::end_user(CUSTOMER_RESOLVER, "/end_user")]
#[case::agent(AGENT_RESOLVER, "/agent")]
#[tokio::test]
async fn route_every_prefix_answers_the_missing_dates_error(
    #[case] resolver: EntityScopeResolver,
    #[case] prefix: &str,
) {
    let router = export_routes(resolver).with_state(connected(Vec::new()));
    let uri = format!("{prefix}/daily/activity/export");
    let reply = get(router, Some(&admin()), &uri).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{uri}");
    assert_eq!(
        reply.body, r#"{"detail":{"error":"Please provide start_date and end_date"}}"#,
        "{uri}"
    );
}

#[tokio::test]
async fn route_default_export_is_csv_with_no_store_headers() {
    let reply = get(app(connected(Vec::new())), Some(&admin()), USER_EXPORT).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(header(&reply, "content-type"), "text/csv; charset=utf-8");
    assert_eq!(header(&reply, "cache-control"), "no-store");
    assert_eq!(
        header(&reply, "content-disposition"),
        r#"attachment; filename="user-usage-2024-01-01-2024-01-02-daily.csv""#
    );
    assert_eq!(reply.body, HEADER_LINE);
}

#[tokio::test]
async fn route_json_format_streams_an_empty_array() {
    let reply = get(
        app(connected(Vec::new())),
        Some(&admin()),
        &format!("{USER_EXPORT}&format=json"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(header(&reply, "content-type"), "application/json");
    assert_eq!(
        header(&reply, "content-disposition"),
        r#"attachment; filename="user-usage-2024-01-01-2024-01-02-daily.json""#
    );
    assert_eq!(reply.body, "[]");
}

#[tokio::test]
async fn route_export_type_changes_the_file_name() {
    let reply = get(
        app(connected(Vec::new())),
        Some(&admin()),
        &format!("{USER_EXPORT}&export_type=daily_with_users"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        header(&reply, "content-disposition"),
        r#"attachment; filename="user-usage-2024-01-01-2024-01-02-daily_with_users.csv""#
    );
    assert_eq!(reply.body, HEADER_LINE);
}

// The customer scope needs a database for end-user aliases, so the alias is proven through its admin denial.
#[tokio::test]
async fn route_the_end_user_alias_is_the_customer_scope() {
    let reply = get(
        app(connected(Vec::new())),
        Some(&internal_user(Some("bob"))),
        "/end_user/daily/activity/export?start_date=2024-01-01&end_date=2024-01-02",
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"Admin-only endpoint. Your user role=internal_user"}}"#
    );
}

#[tokio::test]
async fn route_a_file_format_parameter_is_ignored() {
    let reply = get(
        app(connected(Vec::new())),
        Some(&admin()),
        &format!("{USER_EXPORT}&file_format=json"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(header(&reply, "content-type"), "text/csv; charset=utf-8");
    assert_eq!(reply.body, HEADER_LINE);
}

#[tokio::test]
async fn route_an_unknown_export_type_is_422() {
    let reply = get(
        app(connected(Vec::new())),
        Some(&admin()),
        &format!("{USER_EXPORT}&export_type=weekly"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        r#"{"detail":[{"type":"enum","loc":["query","export_type"],"msg":"Input should be 'daily', 'daily_with_keys', 'daily_with_models' or 'daily_with_users'"}]}"#
    );
}

#[tokio::test]
async fn route_an_unknown_format_is_422() {
    let reply = get(
        app(connected(Vec::new())),
        Some(&admin()),
        &format!("{USER_EXPORT}&format=xml"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        r#"{"detail":[{"type":"literal_error","loc":["query","format"],"msg":"Input should be 'csv' or 'json'"}]}"#
    );
}

#[tokio::test]
async fn route_an_uppercase_format_is_422() {
    let reply = get(
        app(connected(Vec::new())),
        Some(&admin()),
        &format!("{USER_EXPORT}&format=CSV"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        r#"{"detail":[{"type":"literal_error","loc":["query","format"],"msg":"Input should be 'csv' or 'json'"}]}"#
    );
}

#[tokio::test]
async fn route_a_malformed_timezone_is_422() {
    let reply = get(
        app(connected(Vec::new())),
        Some(&admin()),
        &format!("{USER_EXPORT}&timezone=east"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        r#"{"detail":[{"type":"int_parsing","loc":["query","timezone"],"msg":"Input should be a valid integer, unable to parse string as an integer"}]}"#
    );
}

#[tokio::test]
async fn route_a_malformed_boolean_is_422() {
    let reply = get(
        app(connected(Vec::new())),
        Some(&admin()),
        &format!("{USER_EXPORT}&include_current_utc_day=maybe"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        r#"{"detail":[{"type":"bool_parsing","loc":["query","include_current_utc_day"],"msg":"Input should be a valid boolean, unable to interpret input"}]}"#
    );
    let with_true = query::decode(
        Entity::User,
        Some("include_current_utc_day=true&timezone=480"),
    )
    .expect("the true boolean");
    let EntityQueryParams::User(true_params) = with_true.params else {
        panic!("a user export has the user query");
    };
    assert!(true_params.include_current_utc_day);
    assert_eq!(true_params.timezone, Some(480));
    let with_false = query::decode(Entity::User, Some("include_current_utc_day=false"))
        .expect("the false boolean");
    let EntityQueryParams::User(false_params) = with_false.params else {
        panic!("a user export has the user query");
    };
    assert!(!false_params.include_current_utc_day);
}

// pydantic's ten remaining boolean spellings, at any case: each one decodes to its value.
#[rstest]
#[case::one("1", true)]
#[case::t("t", true)]
#[case::y("y", true)]
#[case::on("on", true)]
#[case::yes("yes", true)]
#[case::zero("0", false)]
#[case::f("f", false)]
#[case::n("n", false)]
#[case::off("off", false)]
#[case::no("no", false)]
fn route_every_pydantic_boolean_spelling_decodes(#[case] word: &str, #[case] expected: bool) {
    let raw = format!("include_current_utc_day={word}");
    let request = query::decode(Entity::User, Some(raw.as_str())).expect("the boolean spelling");
    let EntityQueryParams::User(params) = request.params else {
        panic!("a user export has the user query");
    };
    assert_eq!(params.include_current_utc_day, expected);
}

#[tokio::test]
async fn route_the_query_issues_keep_the_parameter_order() {
    let reply = get(
        app(connected(Vec::new())),
        Some(&admin()),
        "/user/daily/activity/export?timezone=east&export_type=weekly&format=xml",
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        r#"{"detail":[{"type":"int_parsing","loc":["query","timezone"],"msg":"Input should be a valid integer, unable to parse string as an integer"},{"type":"enum","loc":["query","export_type"],"msg":"Input should be 'daily', 'daily_with_keys', 'daily_with_models' or 'daily_with_users'"},{"type":"literal_error","loc":["query","format"],"msg":"Input should be 'csv' or 'json'"}]}"#
    );
}

#[tokio::test]
async fn route_a_missing_database_is_500() {
    let reply = get(app(disconnected()), Some(&admin()), USER_EXPORT).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys"}}"#
    );
}

#[tokio::test]
async fn route_the_database_check_beats_an_unknown_format() {
    let reply = get(
        app(disconnected()),
        Some(&admin()),
        &format!("{USER_EXPORT}&format=xml"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(reply.body.contains("DB not connected"));
}

#[tokio::test]
async fn route_missing_dates_are_400() {
    let reply = get(
        app(connected(Vec::new())),
        Some(&admin()),
        "/user/daily/activity/export",
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"Please provide start_date and end_date"}}"#
    );
}

#[tokio::test]
async fn route_a_reversed_range_is_400() {
    let reply = get(
        app(connected(Vec::new())),
        Some(&admin()),
        "/user/daily/activity/export?start_date=2024-01-02&end_date=2024-01-01",
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"end_date must be on or after start_date"}}"#
    );
}

#[tokio::test]
async fn route_a_non_canonical_date_is_400() {
    let reply = get(
        app(connected(Vec::new())),
        Some(&admin()),
        "/user/daily/activity/export?start_date=2024-1-01&end_date=2024-01-02",
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"start_date and end_date must be valid YYYY-MM-DD dates"}}"#
    );
}

#[tokio::test]
async fn route_a_range_over_400_days_is_400() {
    let reply = get(
        app(connected(Vec::new())),
        Some(&admin()),
        "/user/daily/activity/export?start_date=2023-01-01&end_date=2024-12-31",
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"Date range must be at most 400 days"}}"#
    );
}

#[tokio::test]
async fn route_another_users_scope_is_403() {
    let reply = get(
        app(connected(Vec::new())),
        Some(&internal_user(Some("bob"))),
        &format!("{USER_EXPORT}&user_id=alice"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"Non-admin users can only view their own spend data."}}"#
    );
}

#[tokio::test]
async fn route_a_service_account_is_403() {
    let reply = get(
        app(connected(Vec::new())),
        Some(&internal_user(None)),
        USER_EXPORT,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"Service-account keys cannot query user analytics. Use a user-bound key, or call as a proxy admin."}}"#
    );
}

#[tokio::test]
async fn route_a_customer_export_needs_an_admin() {
    let reply = get(
        app(connected(Vec::new())),
        Some(&internal_user(Some("bob"))),
        "/customer/daily/activity/export?start_date=2024-01-01&end_date=2024-01-02",
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"Admin-only endpoint. Your user role=internal_user"}}"#
    );
}

#[tokio::test]
async fn route_a_non_admin_user_exports_their_own_rows() {
    let reply = get(
        app(connected(vec![Ok(sample_row("2024-01-01"))])),
        Some(&internal_user(Some("alice"))),
        USER_EXPORT,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, format!("{HEADER_LINE}{SAMPLE_CSV}"));
}

#[tokio::test]
async fn route_a_tag_export_succeeds_for_an_admin() {
    let reply = get(
        app(connected(vec![Ok(sample_row("2024-01-01"))])),
        Some(&admin()),
        "/tag/daily/activity/export?start_date=2024-01-01&end_date=2024-01-02",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        header(&reply, "content-disposition"),
        r#"attachment; filename="tag-usage-2024-01-01-2024-01-02-daily.csv""#
    );
    assert_eq!(reply.body, format!("{HEADER_LINE}{SAMPLE_CSV}"));
}

#[tokio::test]
async fn route_a_failed_customer_scope_is_500() {
    let (logs, _guard) = capture_logs();
    let reply = get(
        app(connected(Vec::new())),
        Some(&admin()),
        "/customer/daily/activity/export?start_date=2024-01-01&end_date=2024-01-02",
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        reply
            .body
            .starts_with(r#"{"detail":{"error":"Failed to fetch analytics: "#)
    );
    assert!(logs.contents().contains("Daily activity export failed: "));
}

#[tokio::test]
async fn route_a_post_is_405_with_allow_get() {
    let response = send(app(connected(Vec::new())), None, Method::POST, USER_EXPORT).await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        response
            .headers()
            .get(ALLOW)
            .and_then(|value| value.to_str().ok()),
        Some("GET")
    );
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    assert_eq!(
        body,
        Bytes::from_static(br#"{"detail":"Method Not Allowed"}"#)
    );
}

#[tokio::test]
async fn route_a_head_request_is_405_without_a_body() {
    let response = send(app(connected(Vec::new())), None, Method::HEAD, USER_EXPORT).await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    assert!(body.is_empty());
}

#[tokio::test]
async fn route_no_credentials_is_401_before_the_database_check() {
    let reply = get(app(disconnected()), None, USER_EXPORT).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.body,
        r#"{"error":{"message":"Authentication Error, No api key passed in.","type":"auth_error","param":"None","code":"401"}}"#
    );
}

#[rstest]
#[case::daily(ExportType::Daily, "daily")]
#[case::daily_with_keys(ExportType::DailyWithKeys, "daily_with_keys")]
#[case::daily_with_models(ExportType::DailyWithModels, "daily_with_models")]
#[case::daily_with_users(ExportType::DailyWithUsers, "daily_with_users")]
fn filename_the_name_is_the_entity_dates_export_type_and_extension(
    #[case] export_type: ExportType,
    #[case] name: &str,
) {
    let csv_name = filename::export_filename(
        Entity::Team,
        "2024-01-01",
        "2024-01-02",
        export_type,
        FileFormat::Csv,
    )
    .expect("the file name");
    assert_eq!(
        csv_name,
        format!("team-usage-2024-01-01-2024-01-02-{name}.csv")
    );
    let json_name = filename::export_filename(
        Entity::Team,
        "2024-01-01",
        "2024-01-02",
        export_type,
        FileFormat::Json,
    )
    .expect("the file name");
    assert_eq!(
        json_name,
        format!("team-usage-2024-01-01-2024-01-02-{name}.json")
    );
}

#[rstest]
#[case::user(Entity::User)]
#[case::team(Entity::Team)]
#[case::tag(Entity::Tag)]
#[case::organization(Entity::Organization)]
#[case::customer(Entity::Customer)]
#[case::agent(Entity::Agent)]
fn filename_the_entity_names_are_the_resolver_names(#[case] entity: Entity) {
    let name = filename::export_filename(
        entity,
        "2024-01-01",
        "2024-01-02",
        ExportType::Daily,
        FileFormat::Csv,
    )
    .expect("the file name");
    assert_eq!(
        name,
        format!("{}-usage-2024-01-01-2024-01-02-daily.csv", entity.name())
    );
}

#[test]
fn filename_the_content_disposition_wraps_the_name_in_quotes() {
    let name = filename::export_filename(
        Entity::Customer,
        "2024-01-01",
        "2024-01-02",
        ExportType::DailyWithKeys,
        FileFormat::Json,
    )
    .expect("the file name");
    let disposition = filename::content_disposition(&name).expect("the disposition");
    assert_eq!(
        disposition.to_str().expect("the disposition text"),
        r#"attachment; filename="customer-usage-2024-01-01-2024-01-02-daily_with_keys.json""#
    );
}

#[test]
fn filename_a_non_iso_date_is_an_error() {
    let error = filename::export_filename(
        Entity::User,
        "2024-1-01",
        "2024-01-02",
        ExportType::Daily,
        FileFormat::Csv,
    )
    .expect_err("the invalid date");
    assert_eq!(error.text, "2024-1-01");
    assert_eq!(error.to_string(), "Invalid isoformat string: '2024-1-01'");
}

#[test]
fn filename_an_impossible_date_is_an_error() {
    let error = filename::export_filename(
        Entity::User,
        "2024-01-01",
        "2024-02-31",
        ExportType::Daily,
        FileFormat::Csv,
    )
    .expect_err("the impossible date");
    assert_eq!(error.text, "2024-02-31");
}

#[test]
fn csv_the_header_is_the_seventeen_field_names_with_crlf() {
    assert_eq!(csv::header(), HEADER_LINE);
    assert_eq!(csv::HEADER.len(), 17);
}

#[test]
fn csv_a_cell_quotes_commas_quotes_cr_and_lf() {
    assert_eq!(csv::cell_text("plain"), "plain");
    assert_eq!(csv::cell_text("a,b"), "\"a,b\"");
    assert_eq!(csv::cell_text("a\"b"), "\"a\"\"b\"");
    assert_eq!(csv::cell_text("a\rb"), "\"a\rb\"");
    assert_eq!(csv::cell_text("a\nb"), "\"a\nb\"");
}

#[test]
fn csv_the_formula_guard_prefixes_one_quote_before_quoting() {
    assert_eq!(csv::cell_text("=cmd"), "'=cmd");
    assert_eq!(csv::cell_text("+1"), "'+1");
    assert_eq!(csv::cell_text("-x"), "'-x");
    assert_eq!(csv::cell_text("@x"), "'@x");
    assert_eq!(csv::cell_text("\tx"), "'\tx");
    assert_eq!(csv::cell_text("\rx"), "\"'\rx\"");
    assert_eq!(csv::cell_text("=1,2"), "\"'=1,2\"");
    assert_eq!(csv::cell_text("x=1"), "x=1");
}

#[test]
fn csv_only_strings_are_guarded_so_numbers_keep_their_sign() {
    let mut row = sample_row("2024-01-01");
    row.entity_alias = Some("-alice".to_owned());
    let line = csv::row(&row);
    assert!(line.contains(",'-alice,"));
    assert!(line.contains(",-0.5,"));
}

#[test]
fn csv_a_row_lists_every_field_in_order_with_empty_cells_for_none() {
    assert_eq!(csv::row(&sample_row("2024-01-01")), SAMPLE_CSV);
    assert_eq!(csv::row(&sample_row("2024-01-01")).matches(',').count(), 16);
}

#[tokio::test]
async fn encode_an_empty_csv_export_is_the_header_only() {
    let collected =
        collect_chunks(chunks(FileFormat::Csv, None, rows_stream(Vec::new()), 10)).await;
    assert_eq!(collected, vec![Ok(HEADER_LINE.to_owned())]);
}

#[tokio::test]
async fn encode_an_empty_json_export_is_exactly_two_brackets() {
    let collected =
        collect_chunks(chunks(FileFormat::Json, None, rows_stream(Vec::new()), 10)).await;
    assert_eq!(collected, vec![Ok("[]".to_owned())]);
}

#[tokio::test]
async fn encode_csv_rows_follow_the_header() {
    let collected = collect_chunks(chunks(
        FileFormat::Csv,
        Some(sample_row("2024-01-01")),
        rows_stream(Vec::new()),
        10,
    ))
    .await;
    assert_eq!(
        collected,
        vec![Ok(HEADER_LINE.to_owned()), Ok(SAMPLE_CSV.to_owned())]
    );
}

#[test]
fn encode_json_rows_are_compact_objects_in_field_order() {
    assert_eq!(
        wire::row(&sample_row("2024-01-01")).expect("the row"),
        SAMPLE_JSON
    );
    assert_eq!(SAMPLE_JSON.matches("null").count(), 2);
}

#[tokio::test]
async fn encode_json_the_first_row_opens_the_array_and_later_rows_carry_the_comma() {
    let collected = collect_chunks(chunks(
        FileFormat::Json,
        Some(sample_row("2024-01-01")),
        rows_stream(vec![Ok(sample_row("2024-01-02"))]),
        10,
    ))
    .await;
    let second = SAMPLE_JSON.replace("2024-01-01", "2024-01-02");
    assert_eq!(
        collected,
        vec![
            Ok(format!("[{SAMPLE_JSON}")),
            Ok(format!(",{second}")),
            Ok("]".to_owned()),
        ]
    );
}

#[tokio::test]
async fn encode_json_integral_floats_keep_a_decimal_point() {
    let mut row = sample_row("2024-01-01");
    row.spend = Decimal::new(20, 1);
    let text = wire::row(&row).expect("the row");
    assert!(text.contains(r#""spend":2.0,"#));
}

#[test]
fn encode_csv_integral_floats_print_the_shortest_text() {
    let mut row = sample_row("2024-01-01");
    row.spend = Decimal::new(20, 1);
    assert!(csv::row(&row).contains(",2,2.75,"));
}

#[test]
fn failure_status_code_is_the_http_status_or_500() {
    assert_eq!(
        ExportError::Http(403, "denied".to_owned()).status_code(),
        403
    );
    assert_eq!(ExportError::Failed("boom".to_owned()).status_code(), 500);
    let check = ExportError::from_scope(DailyActivityScopeError::Database(
        ProxyCheckError::Database {
            message: "read failed".to_owned(),
        },
    ));
    assert_eq!(check.status_code(), 500);
    assert_eq!(check.to_string(), "read failed");
}

#[tokio::test]
async fn failure_a_first_row_error_is_500_with_the_generic_detail_and_logged() {
    let (logs, _guard) = capture_logs();
    let reply = get(
        app(connected(vec![Err(ExportFailure {
            message: "first page failed".to_owned(),
        })])),
        Some(&admin()),
        USER_EXPORT,
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.body,
        r#"{"detail":{"error":"Failed to fetch analytics: first page failed"}}"#
    );
    assert!(
        logs.contents()
            .contains("Daily activity export failed: first page failed")
    );
}

#[tokio::test]
async fn failure_a_stream_error_ends_the_body_and_is_logged() {
    let (logs, _guard) = capture_logs();
    let stream = chunks(
        FileFormat::Json,
        Some(sample_row("2024-01-01")),
        rows_stream(vec![Err(ExportFailure {
            message: "later page failed".to_owned(),
        })]),
        10,
    );
    let collected = collect_chunks(stream).await;
    assert_eq!(collected.len(), 2_usize);
    assert_eq!(collected[0], Ok(format!("[{SAMPLE_JSON}")));
    assert_eq!(collected[1], Err("later page failed".to_owned()));
    assert!(
        logs.contents()
            .contains("Daily activity export stream failed: later page failed")
    );
}

#[test]
fn limit_the_cap_is_one_million_rows() {
    assert_eq!(EXPORT_MAX_ROWS, 1_000_000_usize);
}

#[tokio::test]
async fn limit_exactly_the_maximum_rows_finish_normally() {
    let (logs, _guard) = capture_logs();
    let collected = collect_chunks(chunks(
        FileFormat::Csv,
        Some(sample_row("2024-01-01")),
        rows_stream(vec![Ok(sample_row("2024-01-02"))]),
        2,
    ))
    .await;
    assert_eq!(collected.len(), 3_usize);
    assert!(collected.iter().all(Result::is_ok));
    assert!(!logs.contents().contains("stopped at"));
}

#[tokio::test]
async fn limit_one_more_json_row_ends_with_an_error_and_no_closing_bracket() {
    let (logs, _guard) = capture_logs();
    let collected = collect_chunks(chunks(
        FileFormat::Json,
        Some(sample_row("2024-01-01")),
        rows_stream(vec![
            Ok(sample_row("2024-01-02")),
            Ok(sample_row("2024-01-03")),
        ]),
        2,
    ))
    .await;
    let second = SAMPLE_JSON.replace("2024-01-01", "2024-01-02");
    assert_eq!(collected.len(), 3_usize);
    assert_eq!(collected[0], Ok(format!("[{SAMPLE_JSON}")));
    assert_eq!(collected[1], Ok(format!(",{second}")));
    assert_eq!(
        collected[2],
        Err("Daily activity export stopped at 2 rows".to_owned())
    );
    assert!(
        logs.contents()
            .contains("Daily activity export stopped at 2 rows")
    );
}

#[tokio::test]
async fn limit_one_more_csv_row_sends_only_the_maximum() {
    let collected = collect_chunks(chunks(
        FileFormat::Csv,
        Some(sample_row("2024-01-01")),
        rows_stream(vec![
            Ok(sample_row("2024-01-02")),
            Ok(sample_row("2024-01-03")),
        ]),
        2,
    ))
    .await;
    assert_eq!(collected.len(), 4_usize);
    assert_eq!(collected[0], Ok(HEADER_LINE.to_owned()));
    assert_eq!(collected[1], Ok(SAMPLE_CSV.to_owned()));
    assert_eq!(
        collected[2],
        Ok(SAMPLE_CSV.replace("2024-01-01", "2024-01-02"))
    );
    assert_eq!(
        collected[3],
        Err("Daily activity export stopped at 2 rows".to_owned())
    );
}

#[tokio::test]
async fn limit_zero_rows_allowed_still_errors_on_the_first_row() {
    let collected = collect_chunks(chunks(
        FileFormat::Csv,
        Some(sample_row("2024-01-01")),
        rows_stream(Vec::new()),
        0,
    ))
    .await;
    assert_eq!(collected.len(), 2_usize);
    assert_eq!(
        collected[1],
        Err("Daily activity export stopped at 0 rows".to_owned())
    );
}

#[tokio::test]
async fn limit_rows_stream_one_at_a_time_and_stop_when_the_body_is_dropped() {
    let counter = Arc::new(AtomicUsize::new(0));
    let state = ExportState {
        database: Some(no_pool_stores()),
        users: users(),
        repository: ExportRepositorySource::Scripted(Arc::new(CountingRepository {
            counter: Arc::clone(&counter),
            rows: 5,
        })),
    };
    let response = send(app(state), Some(&admin()), Method::GET, USER_EXPORT).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(counter.load(Ordering::SeqCst), 1);
    let mut body = Box::pin(response.into_body().into_data_stream());
    let header_chunk = body
        .next()
        .await
        .expect("the header chunk")
        .expect("the header chunk");
    assert_eq!(&*header_chunk, HEADER_LINE.as_bytes());
    assert_eq!(counter.load(Ordering::SeqCst), 1);
    let first = body
        .next()
        .await
        .expect("the first row chunk")
        .expect("the first row chunk");
    assert!(first.starts_with(b"row-0,"));
    assert_eq!(counter.load(Ordering::SeqCst), 1);
    let second = body
        .next()
        .await
        .expect("the second row chunk")
        .expect("the second row chunk");
    assert!(second.starts_with(b"row-1,"));
    assert_eq!(counter.load(Ordering::SeqCst), 2);
    drop(body);
    yield_now().await;
    assert_eq!(counter.load(Ordering::SeqCst), 2);
}
