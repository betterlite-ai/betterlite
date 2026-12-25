use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::http::StatusCode;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::team::TeamBase;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_base::auth_context::testing::master_caller;
use clap::Parser as _;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use super::fakes::{member, routes_over, send};
use crate::memory_records::access::TeamRows;
use crate::memory_records::filter::MemoryWhere;
use crate::memory_records::models::{ListResponse, MemoryRow};
use crate::memory_records::store::{MemoryLookupError, MemoryRows};
use crate::memory_routes::postgres::PostgresMemory;
use crate::memory_routes::table::{MemoryChanges, MemoryPage, MemoryTable, NewMemory};

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Database {
    fixture: PostgresFixture,
    pool: Pool,
}

impl Database {
    async fn start() -> Self {
        let configured = Environment::parse_from(["memory-route-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).unwrap();
        let fixture = PostgresFixture::provision_with_statements(configured.as_ref(), statements)
            .resolve()
            .await
            .unwrap();
        let config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(4)
            .build()
            .unwrap();
        Self { fixture, pool }
    }

    fn memory(&self) -> PostgresMemory {
        PostgresMemory {
            store: PostgresStore {
                pool: Some(self.pool.clone()),
            },
        }
    }

    fn routes(&self) -> Router {
        routes_over(&Arc::new(self.memory()))
    }

    async fn stored(&self, sql: &str) -> Vec<tokio_postgres::Row> {
        let client = self.pool.get().await.unwrap();
        client.query(sql, &[]).await.unwrap()
    }

    async fn close(self) {
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }
}

// seeds a rival row between the route's first lookup and its own create
struct Racing {
    inner: PostgresMemory,
    rival: NewMemory,
}

#[async_trait]
impl MemoryRows for Racing {
    async fn newest_memory_row(
        &self,
        filter: &MemoryWhere,
    ) -> Result<Option<MemoryRow>, MemoryLookupError> {
        self.inner.newest_memory_row(filter).await
    }
}

#[async_trait]
impl MemoryTable for Racing {
    async fn create(&self, row: &NewMemory) -> Result<MemoryRow, TableError> {
        drop(self.inner.create(&self.rival).await?);
        self.inner.create(row).await
    }

    async fn count(&self, filter: Option<&MemoryWhere>) -> Result<i64, TableError> {
        self.inner.count(filter).await
    }

    async fn find_page(
        &self,
        filter: Option<&MemoryWhere>,
        page: MemoryPage,
    ) -> Result<Vec<MemoryRow>, TableError> {
        self.inner.find_page(filter, page).await
    }

    async fn update(
        &self,
        memory_id: &str,
        changes: &MemoryChanges,
    ) -> Result<Option<MemoryRow>, TableError> {
        self.inner.update(memory_id, changes).await
    }

    async fn delete(&self, memory_id: &str) -> Result<Option<MemoryRow>, TableError> {
        self.inner.delete(memory_id).await
    }
}

#[async_trait]
impl TeamRows for Racing {
    async fn find_team(&self, team_id: &str) -> Result<Option<TeamBase<String>>, TeamQueryError> {
        self.inner.find_team(team_id).await
    }
}

fn rival(user_id: &str, team_id: &str) -> NewMemory {
    NewMemory {
        key: "k".to_owned(),
        value: "rival".to_owned(),
        metadata: None,
        user_id: Some(user_id.to_owned()),
        team_id: Some(team_id.to_owned()),
        author: Some(user_id.to_owned()),
    }
}

fn keys(listed: &ListResponse) -> Vec<&str> {
    listed
        .memories
        .iter()
        .map(|memory| memory.key.as_str())
        .collect()
}

#[tokio::test]
async fn create_reads_back_and_refuses_a_duplicate_key() {
    let database = Database::start().await;
    let routes = database.routes();
    let body = r#"{"key":"team/notes","value":"v","metadata":{"tag":"x"}}"#;
    let (created_status, created_text) =
        send(&routes, "POST", "/v1/memory", body, Some(master_caller())).await;
    assert_eq!(created_status, StatusCode::OK, "{created_text}");
    let created: MemoryRow = serde_json::from_str(&created_text).unwrap();
    assert_eq!(created.created_by.as_deref(), Some("default_user_id"));
    assert_eq!(created.updated_by.as_deref(), Some("default_user_id"));
    assert!(created.created_at.is_some());
    let (read_status, read_text) = send(
        &routes,
        "GET",
        "/v1/memory/team/notes",
        "",
        Some(master_caller()),
    )
    .await;
    assert_eq!(read_status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<MemoryRow>(&read_text).unwrap(),
        created
    );
    let (again_status, again_text) = send(
        &routes,
        "POST",
        "/v1/memory",
        body,
        Some(member("alice", "team-a")),
    )
    .await;
    assert_eq!(again_status, StatusCode::CONFLICT);
    assert_eq!(
        again_text,
        r#"{"detail":"Memory with key 'team/notes' already exists."}"#
    );
    database.close().await;
}

async fn listed(routes: &Router, query: &str, user_id: &str, team_id: &str) -> ListResponse {
    let uri = format!("/v1/memory?{query}");
    let (_, text) = send(routes, "GET", &uri, "", Some(member(user_id, team_id))).await;
    serde_json::from_str(&text).unwrap()
}

// three of alice's notes with fixed clocks out of key order, and carol's note in another team
const SEEDED_NOTES: &str = r#"INSERT INTO "LiteLLM_MemoryTable" ("memory_id", "key", "value", "user_id", "team_id", "updated_at") VALUES
    ('mem-1', 'notes/1', 'a', 'alice', 'team-a', '2026-01-01'),
    ('mem-2', 'notes/2', 'b', 'alice', 'team-a', '2026-01-03'),
    ('mem-3', 'notes/3', 'c', 'alice', 'team-a', '2026-01-02'),
    ('mem-carol', 'notes/carol', 'd', 'carol', 'team-b', '2026-01-04')"#;

async fn seeded() -> (Database, Router) {
    let database = Database::start().await;
    let client = database.pool.get().await.unwrap();
    client.batch_execute(SEEDED_NOTES).await.unwrap();
    drop(client);
    let routes = database.routes();
    (database, routes)
}

#[tokio::test]
async fn list_counts_then_pages_newest_first() {
    let (database, routes) = seeded().await;
    let page_one = listed(&routes, "search=notes/&page_size=2", "alice", "team-a").await;
    assert_eq!(
        (page_one.total, keys(&page_one)),
        (3, vec!["notes/2", "notes/3"])
    );
    let page_two = listed(
        &routes,
        "key_prefix=notes/&page=2&page_size=2",
        "alice",
        "team-a",
    )
    .await;
    assert_eq!((page_two.total, keys(&page_two)), (3, vec!["notes/1"]));
    let exact = listed(&routes, "key=notes/3", "alice", "team-a").await;
    assert_eq!((exact.total, keys(&exact)), (1, vec!["notes/3"]));
    database.close().await;
}

#[tokio::test]
async fn search_stays_inside_the_caller_visibility() {
    let (database, routes) = seeded().await;
    let carol = listed(&routes, "search=notes/", "carol", "team-b").await;
    assert_eq!((carol.total, keys(&carol)), (1, vec!["notes/carol"]));
    let by_id = listed(&routes, "search=mem-1", "alice", "team-a").await;
    assert_eq!(keys(&by_id), vec!["notes/1"]);
    let hidden = listed(&routes, "search=mem-1", "carol", "team-b").await;
    assert_eq!((hidden.total, keys(&hidden)), (0, Vec::<&str>::new()));
    let (_, text) = send(
        &routes,
        "GET",
        "/v1/memory?search=notes/",
        "",
        Some(master_caller()),
    )
    .await;
    let everything: ListResponse = serde_json::from_str(&text).unwrap();
    assert_eq!(everything.total, 4);
    database.close().await;
}

#[tokio::test]
async fn put_race_updates_the_row_the_caller_owns() {
    let database = Database::start().await;
    let racing = Arc::new(Racing {
        inner: database.memory(),
        rival: rival("alice", "team-a"),
    });
    let body = r#"{"value":"mine"}"#;
    let (status, text) = send(
        &routes_over(&racing),
        "PUT",
        "/v1/memory/k",
        body,
        Some(member("alice", "team-a")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(
        serde_json::from_str::<MemoryRow>(&text).unwrap().value,
        "mine"
    );
    let rows = database
        .stored(r#"SELECT "value" FROM "LiteLLM_MemoryTable""#)
        .await;
    let values: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
    assert_eq!(values, vec!["mine".to_owned()]);
    database.close().await;
}

#[tokio::test]
async fn put_race_on_a_hidden_row_is_a_409() {
    let database = Database::start().await;
    let racing = Arc::new(Racing {
        inner: database.memory(),
        rival: rival("carol", "team-b"),
    });
    let body = r#"{"value":"mine"}"#;
    let (status, text) = send(
        &routes_over(&racing),
        "PUT",
        "/v1/memory/k",
        body,
        Some(member("alice", "team-a")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(text, r#"{"detail":"Memory with key 'k' already exists."}"#);
    let rows = database
        .stored(r#"SELECT "value" FROM "LiteLLM_MemoryTable""#)
        .await;
    let values: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
    assert_eq!(values, vec!["rival".to_owned()]);
    database.close().await;
}

#[tokio::test]
async fn put_keeps_absent_metadata_and_stores_an_explicit_null() {
    let database = Database::start().await;
    let routes = database.routes();
    let alice = || Some(member("alice", "team-a"));
    let body = r#"{"key":"k","value":"v","metadata":{"tag":"x"}}"#;
    send(&routes, "POST", "/v1/memory", body, alice()).await;
    let (_, kept) = send(&routes, "PUT", "/v1/memory/k", r#"{"value":"w"}"#, alice()).await;
    assert!(
        kept.contains(r#""value":"w","metadata":{"tag":"x"}"#),
        "{kept}"
    );
    let cleared_body = r#"{"value":"z","metadata":null}"#;
    let (_, cleared) = send(&routes, "PUT", "/v1/memory/k", cleared_body, alice()).await;
    assert!(
        cleared.contains(r#""value":"z","metadata":null"#),
        "{cleared}"
    );
    let plain = r#"{"key":"plain","value":"v","metadata":null}"#;
    send(&routes, "POST", "/v1/memory", plain, alice()).await;
    let rows = database
        .stored(r#"SELECT "key", "metadata" IS NULL, jsonb_typeof("metadata") FROM "LiteLLM_MemoryTable" ORDER BY "key""#)
        .await;
    let columns: Vec<(String, bool, Option<String>)> = rows
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    assert_eq!(
        columns,
        vec![
            ("k".to_owned(), false, Some("null".to_owned())),
            ("plain".to_owned(), true, None),
        ]
    );
    database.close().await;
}

#[tokio::test]
async fn teammate_reads_a_personal_row_but_cannot_change_it() {
    let database = Database::start().await;
    let routes = database.routes();
    let alice = || Some(member("alice", "team-a"));
    let bob = || Some(member("bob", "team-a"));
    send(
        &routes,
        "POST",
        "/v1/memory",
        r#"{"key":"k","value":"v"}"#,
        alice(),
    )
    .await;
    let (read, _) = send(&routes, "GET", "/v1/memory/k", "", bob()).await;
    assert_eq!(read, StatusCode::OK);
    let denied = r#"{"detail":"You do not have permission to modify this memory entry."}"#;
    let (put_status, put_text) =
        send(&routes, "PUT", "/v1/memory/k", r#"{"value":"x"}"#, bob()).await;
    assert_eq!(
        (put_status, put_text.as_str()),
        (StatusCode::FORBIDDEN, denied)
    );
    let (refused, refused_text) = send(&routes, "DELETE", "/v1/memory/k", "", bob()).await;
    assert_eq!(
        (refused, refused_text.as_str()),
        (StatusCode::FORBIDDEN, denied)
    );
    let (deleted, deleted_text) = send(&routes, "DELETE", "/v1/memory/k", "", alice()).await;
    assert_eq!(
        (deleted, deleted_text.as_str()),
        (StatusCode::OK, r#"{"key":"k","deleted":true}"#)
    );
    let (gone, _) = send(&routes, "GET", "/v1/memory/k", "", alice()).await;
    assert_eq!(gone, StatusCode::NOT_FOUND);
    database.close().await;
}
