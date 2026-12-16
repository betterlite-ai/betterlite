#![cfg(test)]

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use betterlite_db::key_repository::table::columns::TokenColumn;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::table_ops::{DEFAULT_ACQUIRE_TIMEOUT, DEFAULT_QUERY_TIMEOUT, TableSettings};
use betterlite_db::team_repository::repository::TeamTable;
use betterlite_policy::records::resolution::AttachmentImpactResponse;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::{fs, sync::Arc, time::Duration};
use tempfile::NamedTempFile;
use tokio::time::timeout;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;
use tracing::subscriber::set_default;

use super::error::AttachmentImpactError;
use super::estimate::{AttachmentImpact, append_keys, row_limit_from_env};
use super::matching::{alias_filter, filter_by_tags, tags_of};
use super::request::decode_impact_request;
use super::route::routes;
use super::store::{Row, Selection};

#[rstest]
#[case::absent(None, &[])]
#[case::null(Some("null"), &[])]
#[case::bad(Some("bad"), &[])]
#[case::bad_inner(Some(r#""bad""#), &[])]
#[case::non_object(Some("[1]"), &[])]
#[case::missing(Some("{}"), &[])]
#[case::no_tags(Some(r#"{"tags":null}"#), &[])]
#[case::string(Some(r#"{"tags":"abc"}"#), &[])]
#[case::empty(Some(r#"{"tags":[]}"#), &[])]
#[case::encoded(Some(r#""{\"tags\":[\"x\"]}""#), &["x"])]
#[case::mixed(Some(r#"{"tags":[1,"a",null,"",{},"b"]}"#), &["a","","b"])]
fn matching_metadata(#[case] raw: Option<&str>, #[case] expected: &[&str]) {
    assert_eq!(tags_of(raw), expected);
}

#[test]
fn matching_keeps_order_and_counts_each_row_once() {
    let rows = [
        ("one", "prod"),
        ("", "test-a"),
        ("two", "dev-*-x"),
        ("", "Test"),
        ("one", "test-"),
        ("other", "dev-a-x"),
        ("", "dev"),
    ]
    .map(|(alias, tag)| Row {
        alias: alias.to_owned(),
        team_id: None,
        metadata: Some(format!(r#"{{"tags":["unused","{tag}","{tag}"]}}"#)),
    });
    let (names, unnamed) = filter_by_tags(&rows, &["prod", "test-*", "dev-*-x"].map(str::to_owned));
    assert_eq!(names, ["one", "two", "one"]);
    assert_eq!(unnamed, 1);
    let empty = Row {
        alias: "none".to_owned(),
        team_id: None,
        metadata: None,
    };
    assert_eq!(filter_by_tags(&[empty], &["*".to_owned()]), (Vec::new(), 0));
}

#[test]
fn store_filter_order_and_literals() {
    let field = TokenColumn::KeyAlias;
    let filter = alias_filter(field, &["a*", "b", "a*b", r"c%_\*"].map(str::to_owned));
    assert_eq!(
        filter.condition,
        "key_alias = ANY($2) OR key_alias LIKE ANY($3)"
    );
    assert_eq!(filter.values, [vec!["b", "a*b"], vec!["a%", r"c\%\_\\%"]]);
    assert_eq!(alias_filter(field, &[]).condition, "key_alias IS NOT NULL");
    assert_eq!(
        alias_filter(field, &["*".to_owned()]).condition,
        "key_alias LIKE ANY($2)"
    );
    assert_eq!(
        alias_filter(field, &["b".to_owned()]).condition,
        "key_alias = ANY($2)"
    );
}

#[rstest]
#[case::unset(None, 1000)]
#[case::empty(Some(""), 1000)]
#[case::zero(Some("0"), 0)]
#[case::one(Some("1"), 1)]
#[case::positive(Some(" 20 "), 20)]
#[case::max(Some("4294967295"), u32::MAX)]
fn limit_values(#[case] value: Option<&str>, #[case] expected: u32) {
    assert_eq!(row_limit_from_env(value).unwrap(), expected);
}

#[rstest]
#[case::negative("-1")]
#[case::overflow("4294967296")]
#[case::fraction("1.2")]
#[case::invalid("many")]
fn limit_rejects_bad_text(#[case] value: &str) {
    row_limit_from_env(Some(value)).unwrap_err();
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

const SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_TeamTable" (team_id text, team_alias text, metadata jsonb, created_at int);
CREATE TABLE "LiteLLM_VerificationToken" (team_id text, key_alias text, metadata jsonb, created_at int);
INSERT INTO "LiteLLM_TeamTable" VALUES
('t1','tagged','{"tags":["red"]}',4),('t2',NULL,'{"tags":["red"]}',3),
('t3','same',NULL,2),('t4','same',NULL,1),('t5','other',NULL,0);
INSERT INTO "LiteLLM_VerificationToken" VALUES
('t1','skip',NULL,1),('t3','first',NULL,6),('t4','first',NULL,5),
('t4',NULL,'{"tags":["red"]}',7),('t3','tag','"{\"tags\":[\"red\"]}"',3),
('t5','add',NULL,8),('t5','add',NULL,2),('t4','',NULL,4);
"#;

async fn database(limit: u32) -> (PostgresFixture, AttachmentImpact) {
    let url = Environment::parse_from(["impact"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), vec![SCHEMA.to_owned()])
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(2).build().unwrap();
    let store = PostgresStore {
        pool: Some(pool.clone()),
    };
    let impact = AttachmentImpact::new(&pool, &TeamTable { store: &store }, limit);
    (fixture, impact)
}

#[tokio::test]
async fn store_locked_query_expires_and_discards_connection() {
    let (fixture, mut service) = database(1).await;
    assert_eq!(service.settings.query_timeout, DEFAULT_QUERY_TIMEOUT);
    service.settings.query_timeout = Duration::from_millis(100);
    let lock = service.keys.session().await.unwrap();
    lock.batch_execute(r#"BEGIN; LOCK TABLE "LiteLLM_VerificationToken" IN ACCESS EXCLUSIVE MODE"#)
        .await
        .unwrap();
    let request = decode_impact_request(br#"{"policy_name":"p","keys":["*"]}"#).unwrap();
    let error = timeout(Duration::from_secs(5), service.estimate(&request))
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        error,
        AttachmentImpactError::Timeout { operation: "query", deadline, .. }
            if deadline == Duration::from_millis(100)
    ));
    assert_eq!(service.keys.pool.as_ref().unwrap().status().size, 1);
    lock.batch_execute("ROLLBACK").await.unwrap();
    drop(lock);
    drop(service);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn store_exhausted_pool_expires_before_query() {
    let (fixture, mut service) = database(1).await;
    assert_eq!(service.settings.acquire_timeout, DEFAULT_ACQUIRE_TIMEOUT);
    service.settings.acquire_timeout = Duration::from_millis(50);
    let first = service.teams.session().await.unwrap();
    let second = service.teams.session().await.unwrap();
    let request = decode_impact_request(br#"{"policy_name":"p","teams":["*"]}"#).unwrap();
    let error = timeout(Duration::from_secs(5), service.estimate(&request))
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        error,
        AttachmentImpactError::Timeout { operation: "acquire", deadline, .. }
            if deadline == Duration::from_millis(50)
    ));
    drop((first, second, service));
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn store_newest_matching_rows_only() {
    let (fixture, impact) = database(2).await;
    let teams = Selection::AllTeams.fetch(&impact).await.unwrap();
    let keys = Selection::AllKeys.fetch(&impact).await.unwrap();
    let members = Selection::KeysInTeams(&["t1", "t3"])
        .fetch(&impact)
        .await
        .unwrap();
    let aliases = Selection::KeysByAlias(&["tag", "a*"].map(str::to_owned))
        .fetch(&impact)
        .await
        .unwrap();
    let names = |rows: Vec<Row>| rows.into_iter().map(|row| row.alias).collect::<Vec<_>>();
    assert_eq!(names(teams), ["tagged", ""]);
    assert_eq!(names(keys), ["add", ""]);
    assert_eq!(names(members), ["first", "tag"]);
    assert_eq!(names(aliases), ["add", "tag"]);
    drop(impact);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn store_escaped_prefix_before_limit() {
    let (fixture, impact) = database(1).await;
    impact
        .keys
        .session()
        .await
        .unwrap()
        .batch_execute(
            r#"
    INSERT INTO "LiteLLM_VerificationToken" (key_alias,created_at) VALUES
    ('dev%_\one',10),('Dev%_\two',11),('devA_\three',12),('dev%X\four',13),('dev%_five',14)
    "#,
        )
        .await
        .unwrap();
    let matched = Selection::KeysByAlias(&[r"dev%_\*".to_owned()])
        .fetch(&impact)
        .await
        .unwrap();
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].alias, r"dev%_\one");
    let nonnull = Selection::KeysByAlias(&[]).fetch(&impact).await.unwrap();
    assert_eq!(nonnull[0].alias, "dev%_five");
    drop(impact);
    fixture.close_async().await.unwrap();
}

#[rstest]
#[case::tags(r#"{"policy_name":"p","tags":["r*"]}"#,&["tag"],&["tagged"],(1,1))]
#[case::teams(r#"{"policy_name":"p","teams":["sa*"]}"#,&["first","first","tag"],&["same","same"],(2,0))]
#[case::keys(r#"{"policy_name":"p","keys":["*"]}"#,&["add","first","first","tag","add","skip"],&[],(0,0))]
#[case::wildcard(r#"{"policy_name":"p","teams":["*"]}"#,&["add","first","first","tag","add","skip"],&["tagged","same","same","other"],(2,0))]
#[case::none(r#"{"policy_name":"p","teams":["none"]}"#,&[],&[],(0,0))]
#[case::combined(r#"{"policy_name":"p","scope":"local","tags":["red"],"teams":["tagged","same"],"keys":["first","tag","add"]}"#,&["tag","first","first","add","add"],&["tagged","same","same"],(3,1))]
#[tokio::test]
async fn estimate_steps(
    #[case] body: &str,
    #[case] keys: &[&str],
    #[case] teams: &[&str],
    #[case] unnamed: (i64, i64),
) {
    let (fixture, impact) = database(50).await;
    let result = impact
        .estimate(&decode_impact_request(body.as_bytes()).unwrap())
        .await
        .unwrap();
    assert_eq!(result.sample_keys, keys);
    assert_eq!(result.sample_teams, teams);
    assert_eq!(
        (result.unnamed_keys_count, result.unnamed_teams_count),
        unnamed
    );
    assert_eq!(
        result.affected_keys_count,
        i64::try_from(keys.len())
            .unwrap()
            .checked_add(unnamed.0)
            .unwrap()
    );
    assert_eq!(
        result.affected_teams_count,
        i64::try_from(teams.len())
            .unwrap()
            .checked_add(unnamed.1)
            .unwrap()
    );
    drop(impact);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn estimate_samples_after_count() {
    let (fixture, impact) = database(11).await;
    impact.keys.session().await.unwrap().batch_execute(r#"
    INSERT INTO "LiteLLM_TeamTable" SELECT n::text,n::text,NULL,n FROM generate_series(10,21) n;
    INSERT INTO "LiteLLM_VerificationToken" SELECT NULL,n::text,NULL,n FROM generate_series(10,21) n;
    "#).await.unwrap();
    let request =
        decode_impact_request(br#"{"policy_name":"p","keys":["*"],"teams":["*"]}"#).unwrap();
    let result = impact.estimate(&request).await.unwrap();
    assert_eq!(
        (result.affected_keys_count, result.affected_teams_count),
        (11, 11)
    );
    assert_eq!(
        result.sample_keys,
        ["21", "20", "19", "18", "17", "16", "15", "14", "13", "12"]
    );
    assert_eq!(result.sample_teams, result.sample_keys);
    drop(impact);
    fixture.close_async().await.unwrap();
}

fn disconnected() -> AttachmentImpact {
    AttachmentImpact {
        keys: PostgresStore { pool: None },
        teams: PostgresStore { pool: None },
        row_limit: 1000,
        settings: TableSettings::default(),
    }
}

#[tokio::test]
async fn estimate_no_reads() {
    let service = disconnected();
    let global = decode_impact_request(
        br#"{"policy_name":"p","scope":"*","tags":["*"],"teams":["*"],"keys":["*"]}"#,
    )
    .unwrap();
    assert_eq!(
        service.estimate(&global).await.unwrap(),
        AttachmentImpactResponse {
            affected_keys_count: -1,
            affected_teams_count: -1,
            unnamed_keys_count: 0,
            unnamed_teams_count: 0,
            sample_keys: vec!["(global scope \u{2014} affects all keys)".to_owned()],
            sample_teams: vec!["(global scope \u{2014} affects all teams)".to_owned()]
        }
    );
    let models = decode_impact_request(br#"{"policy_name":"p","models":["*"]}"#).unwrap();
    assert_eq!(
        service.estimate(&models).await.unwrap(),
        AttachmentImpactResponse::default()
    );
}

async fn post(state: Option<AttachmentImpact>, body: &str) -> (StatusCode, String) {
    let request = Request::post("/policies/attachments/estimate-impact")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = routes(state).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[rstest]
#[case::missing("{}")]
#[case::array(r#"["p",null,null,null,null,null,null,false]"#)]
#[case::name(r#"{"policy_name":false}"#)]
#[case::scope(r#"{"policy_name":"p","scope":[]}"#)]
#[case::teams(r#"{"policy_name":"p","teams":[2]}"#)]
#[case::keys(r#"{"policy_name":"p","keys":"a"}"#)]
#[case::tags(r#"{"policy_name":"p","tags":[null]}"#)]
#[case::models(r#"{"policy_name":"p","models":1}"#)]
#[case::default(r#"{"policy_name":"p","default":1}"#)]
#[case::overflow(r#"{"policy_name":"p","priority":2147483648}"#)]
#[case::underflow(r#"{"policy_name":"p","priority":-2147483649}"#)]
#[tokio::test]
async fn route_invalid_before_database(#[case] body: &str) {
    let (status, error) = post(None, body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(error.starts_with(r#"{"detail":["#));
}

#[tokio::test]
async fn route_success_and_failures() {
    let global = r#"{"policy_name":"p","scope":"*","priority":2147483647}"#;
    let tags = r#"{"policy_name":"p","tags":["x"],"priority":-2147483648}"#;
    let missing = (
        StatusCode::INTERNAL_SERVER_ERROR,
        r#"{"detail":"Database not connected"}"#.to_owned(),
    );
    assert_eq!(post(None, global).await, missing);
    assert_eq!(post(None, tags).await, missing);
    let (status, detail) = post(Some(disconnected()), tags).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        detail,
        r#"{"detail":"No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys"}"#
    );
    let empty = r#"{"policy_name":"p","scope":null,"teams":null,"tags":null,"keys":null,"models":null,"priority":null,"extra":2}"#;
    let (ok, result) = post(Some(disconnected()), empty).await;
    assert_eq!(ok, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<AttachmentImpactResponse>(&result).unwrap(),
        AttachmentImpactResponse::default()
    );
}

#[test]
fn estimate_rechecks_alias_results() {
    let mut result = AttachmentImpactResponse::default();
    let rows = ["", "not", "already", "added", "added"].map(|name| Row {
        alias: name.to_owned(),
        team_id: None,
        metadata: None,
    });
    result.sample_keys.push("already".to_owned());
    append_keys(&mut result, Vec::from(rows), Some(&["a*".to_owned()]));
    assert_eq!(result.sample_keys, ["already", "added", "added"]);
    assert_eq!(result.unnamed_keys_count, 0);
}

#[tokio::test]
async fn estimate_skips_unneeded_tables() {
    let (fixture, mut service) = database(2).await;
    service.keys.pool = None;
    let none = decode_impact_request(br#"{"policy_name":"p","teams":["absent"]}"#).unwrap();
    assert_eq!(
        service.estimate(&none).await.unwrap(),
        AttachmentImpactResponse::default()
    );
    service.keys.pool = service.teams.pool.take();
    let only_keys = decode_impact_request(br#"{"policy_name":"p","keys":["first"]}"#).unwrap();
    let result = service.estimate(&only_keys).await.unwrap();
    assert_eq!(result.sample_keys, ["first", "first"]);
    drop(service);
    fixture.close_async().await.unwrap();
}

#[test]
fn route_request_fields_and_defaults() {
    let blank = decode_impact_request(br#"{"policy_name":"p"}"#).unwrap();
    assert_eq!(blank.policy_name, "p");
    assert!(!blank.default);
    assert_eq!(blank.priority, None);
    let explicit =
        decode_impact_request(br#"{"policy_name":"p","priority":0,"default":true,"models":["m"]}"#)
            .unwrap();
    assert_eq!(explicit.priority, Some(0_i32));
    assert!(explicit.default);
    assert_eq!(explicit.models, Some(vec!["m".to_owned()]));
}

#[test]
fn limit_default_and_override() {
    assert_eq!(row_limit_from_env(None).unwrap(), 1000);
    assert_eq!(row_limit_from_env(Some("7")).unwrap(), 7);
    let error = row_limit_from_env(Some("-2")).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("MAX_POLICY_ESTIMATE_IMPACT_ROWS")
    );
}

#[tokio::test]
async fn route_logs_query_failure() {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(Arc::new(log.reopen().unwrap()))
        .with_target(false)
        .without_time()
        .with_ansi(false)
        .finish();
    let guard = set_default(subscriber);
    let (status, _detail) = post(Some(disconnected()), r#"{"policy_name":"p","keys":["*"]}"#).await;
    drop(guard);
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let message = fs::read_to_string(log.path()).unwrap();
    assert!(message.contains("ERROR"));
    assert!(message.contains("Error estimating attachment impact: No DB Connected."));
}

#[tokio::test]
async fn estimate_combines_tag_and_team_reads() {
    let (fixture, service) = database(8).await;
    let mut request = decode_impact_request(br#"{"policy_name":"p","tags":["red"]}"#).unwrap();
    let tagged = service.estimate(&request).await.unwrap();
    assert_eq!(tagged.sample_keys, ["tag"]);
    assert_eq!(tagged.sample_teams, ["tagged"]);
    request.teams = Some(vec!["tagged".to_owned(), "sa*".to_owned()]);
    let combined = service.estimate(&request).await.unwrap();
    assert_eq!(combined.sample_keys, ["tag", "first", "first"]);
    assert_eq!(combined.sample_teams, ["tagged", "same", "same"]);
    assert_eq!(combined.unnamed_keys_count, 3);
    request.tags = None;
    let by_team = service.estimate(&request).await.unwrap();
    assert_eq!(by_team.sample_keys, ["first", "first", "tag", "skip"]);
    drop(service);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn store_zero_limit_applies_to_every_selection() {
    let (fixture, impact) = database(0).await;
    assert!(Selection::AllTeams.fetch(&impact).await.unwrap().is_empty());
    assert!(Selection::AllKeys.fetch(&impact).await.unwrap().is_empty());
    assert!(
        Selection::KeysInTeams(&["t3"])
            .fetch(&impact)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        Selection::KeysByAlias(&["a*".to_owned()])
            .fetch(&impact)
            .await
            .unwrap()
            .is_empty()
    );
    drop(impact);
    fixture.close_async().await.unwrap();
}
