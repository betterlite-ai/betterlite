#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::user_update::Settings as Defaults;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::KeyUserWriteError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use self::support::{admin, execute, parse, postgres_effects};
use crate::key_create_caller::CreateCaller;
use crate::key_patch_fields::error::KeyPatchError;
use crate::ui_sessions::postgres::PostgresUiSessions;
use crate::user_update::effects::UserUpdateEffects;
use crate::user_update::error::UserUpdateError;
use crate::user_update::store::PostgresUserUpdates;

mod after;
mod authz;
mod error;
mod fixtures;
mod live_effects;
mod params;
mod support;
mod workflow;

const INSERT_USER: &str = r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email", "metadata") VALUES ($1, $2, $3::text::jsonb)"#;

const INSERT_UI_SESSIONS: &str = r#"INSERT INTO "LiteLLM_VerificationToken" ("token", "user_id", "team_id", "metadata", "models") VALUES ($1, $2, $3, $4::text::jsonb, ARRAY[]::TEXT[]), ($5, $2, $3, $4::text::jsonb, ARRAY[]::TEXT[])"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn harness() -> (PostgresFixture, Pool, PostgresStore) {
    let url = Environment::parse_from(["user-update-tests"])
        .url
        .filter(|url| !url.is_empty())
        .map(SecretString::from);
    let statements = pinned_schema::statements()
        .await
        .expect("the pinned schema");
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .expect("the postgres fixture");
    let config: tokio_postgres::Config = fixture
        .options
        .url
        .expose_secret()
        .parse()
        .expect("a connection url");
    let pool = Pool::builder(Manager::new(config, NoTls))
        .build()
        .expect("a connection pool");
    let store = PostgresStore {
        pool: Some(pool.clone()),
    };
    (fixture, pool, store)
}

async fn insert_user(pool: &Pool, user_id: &str, email: &str, metadata: &str) {
    let client = pool.get().await.expect("a connection");
    client
        .execute(INSERT_USER, &[&user_id, &email, &metadata])
        .await
        .expect("the seeded user");
}

async fn delete_user(pool: &Pool, user_id: &str) {
    let client = pool.get().await.expect("a connection");
    client
        .execute(
            r#"DELETE FROM "LiteLLM_UserTable" WHERE "user_id" = $1"#,
            &[&user_id],
        )
        .await
        .expect("the row deletes");
}

// LiteLLM_UserTable's relations, which a Prisma row dumps as null because the query includes none.
const PRISMA_RELATIONS: [&str; 7] = [
    "invitations_created",
    "invitations_updated",
    "invitations_user",
    "litellm_organization_table",
    "organization_memberships",
    "object_permission",
    "verified_subjects",
];

fn nested_row(response: &JsonData) -> &BTreeMap<String, JsonData> {
    let JsonData::Object(fields) = response else {
        panic!("the response is an object");
    };
    let Some(JsonData::Object(data)) = fields.get("data") else {
        panic!("the update response carries the row under data");
    };
    data
}

fn assert_prisma_relations(fields: &BTreeMap<String, JsonData>) {
    for name in PRISMA_RELATIONS {
        assert_eq!(
            fields.get(name),
            Some(&JsonData::Null),
            "the {name} relation is null"
        );
    }
}

struct StoredUser {
    alias: Option<String>,
    password: Option<String>,
    max_budget: Option<String>,
    object_permission_id: Option<String>,
    metadata: Option<String>,
    max_parallel_requests: Option<String>,
}

async fn stored_user(pool: &Pool, user_id: &str) -> StoredUser {
    let client = pool.get().await.expect("a connection");
    let row = client
        .query_opt(
            r#"SELECT "user_alias", "password", "max_budget"::text, "object_permission_id", "metadata"::text, "max_parallel_requests"::text FROM "LiteLLM_UserTable" WHERE "user_id" = $1"#,
            &[&user_id],
        )
        .await
        .expect("the user query")
        .expect("the user row");
    StoredUser {
        alias: row.get("user_alias"),
        password: row.get("password"),
        max_budget: row.get("max_budget"),
        object_permission_id: row.get("object_permission_id"),
        metadata: row.get("metadata"),
        max_parallel_requests: row.get("max_parallel_requests"),
    }
}

async fn user_id_by_email(pool: &Pool, email: &str) -> String {
    let client = pool.get().await.expect("a connection");
    let row = client
        .query_one(
            r#"SELECT "user_id" FROM "LiteLLM_UserTable" WHERE "user_email" = $1"#,
            &[&email],
        )
        .await
        .expect("the email query");
    row.get("user_id")
}

async fn permission_servers(pool: &Pool, object_permission_id: &str) -> Option<Vec<String>> {
    let client = pool.get().await.expect("a connection");
    let row = client
        .query_opt(
            r#"SELECT "mcp_servers" FROM "LiteLLM_ObjectPermissionTable" WHERE "object_permission_id" = $1"#,
            &[&object_permission_id],
        )
        .await
        .expect("the permission query")
        .expect("the permission row");
    row.get("mcp_servers")
}

async fn permission_rows(pool: &Pool) -> i64 {
    let client = pool.get().await.expect("a connection");
    client
        .query_one(
            r#"SELECT count(*) FROM "LiteLLM_ObjectPermissionTable""#,
            &[],
        )
        .await
        .expect("the permission count")
        .get(0)
}

fn sealed_callback_var(metadata: &str) -> String {
    let document: JsonData = serde_json::from_str(metadata).expect("the stored metadata is JSON");
    let JsonData::Object(fields) = document else {
        panic!("the stored metadata is an object");
    };
    let Some(JsonData::Array(logging)) = fields.get("logging") else {
        panic!("the logging slot is stored");
    };
    let Some(JsonData::Object(entry)) = logging.first() else {
        panic!("the logging entry is stored");
    };
    let Some(JsonData::Object(vars)) = entry.get("callback_vars") else {
        panic!("the callback variables are stored");
    };
    let Some(JsonData::String(sealed)) = vars.get("api_key") else {
        panic!("the api key is stored");
    };
    sealed.clone()
}

#[tokio::test]
async fn postgres_pinned_rows() {
    let (_fixture, pool, store) = harness().await;
    insert_user(&pool, "u-1", "one@example.com", "{}").await;
    insert_user(
        &pool,
        "u-2",
        "two@example.com",
        r#"{"service_account_id":"sa-1"}"#,
    )
    .await;
    insert_user(&pool, "u-3", "Case@Example.com", "{}").await;
    insert_user(&pool, "u-4", "case@example.com", "{}").await;
    let mut effects = postgres_effects(Some(store));
    let caller = admin();
    let config = Defaults::default();

    pinned_update_links_and_seals(&pool, &caller, &config, &effects).await;
    pinned_reserved_metadata_rejected(&pool, &caller, &config, &effects).await;
    pinned_email_insert(&pool, &caller, &config, &effects).await;
    pinned_email_lookup_is_exact(&pool, &caller, &config, &effects).await;
    pinned_live_effects(&pool, &mut effects).await;
}

async fn pinned_email_lookup_is_exact(
    pool: &Pool,
    caller: &CreateCaller,
    config: &Defaults,
    effects: &dyn UserUpdateEffects,
) {
    let exact = parse(r#"{"user_email":"Case@Example.com","user_alias":"Exact"}"#);
    execute(&exact, caller, config, None, effects)
        .await
        .expect("the exactly cased email updates its own row");
    assert_eq!(
        stored_user(pool, "u-3").await.alias.as_deref(),
        Some("Exact")
    );
    assert_eq!(stored_user(pool, "u-4").await.alias, None);

    let lower = parse(r#"{"user_email":"case@example.com","user_alias":"Lower"}"#);
    execute(&lower, caller, config, None, effects)
        .await
        .expect("the lower-cased email updates its own row");
    assert_eq!(
        stored_user(pool, "u-4").await.alias.as_deref(),
        Some("Lower")
    );
    assert_eq!(
        stored_user(pool, "u-3").await.alias.as_deref(),
        Some("Exact")
    );
}

async fn pinned_update_links_and_seals(
    pool: &Pool,
    caller: &CreateCaller,
    config: &Defaults,
    effects: &dyn UserUpdateEffects,
) {
    let update = parse(
        r#"{"user_id":"u-1","user_alias":"Renamed","max_budget":12.5,"object_permission":{"mcp_servers":["github"]},"metadata":{"logging":[{"callback_vars":{"api_key":"sk-secret"}}]}}"#,
    );
    let response = execute(&update, caller, config, None, effects)
        .await
        .expect("the user update succeeds");
    let data = nested_row(&response);
    assert_prisma_relations(data);
    assert!(
        !data.contains_key("password"),
        "the nested row strips the password"
    );

    let stored = stored_user(pool, "u-1").await;
    assert_eq!(stored.alias.as_deref(), Some("Renamed"));
    assert_eq!(stored.max_budget, Some(String::from("12.5")));
    let permission_id = stored
        .object_permission_id
        .expect("the fresh permission row is linked");
    assert_eq!(
        permission_servers(pool, &permission_id).await,
        Some(vec![String::from("github")])
    );
    let sealed = sealed_callback_var(&stored.metadata.expect("the metadata is stored"));
    assert_ne!(sealed, "sk-secret");
    assert!(sealed.starts_with("litellm_enc:"));
}

async fn pinned_reserved_metadata_rejected(
    pool: &Pool,
    caller: &CreateCaller,
    config: &Defaults,
    effects: &dyn UserUpdateEffects,
) {
    let reserved = parse(r#"{"user_id":"u-2","metadata":{"service_account_id":"sa-2"}}"#);
    let failure = execute(&reserved, caller, config, None, effects)
        .await
        .expect_err("the reserved metadata field is rejected before the write");
    let UserUpdateError::KeyPatch(error) = &failure else {
        panic!("the reserved metadata field is a key-patch failure");
    };
    assert!(matches!(
        error.as_ref(),
        KeyPatchError::ImmutableMetadata { field } if field.as_str() == "service_account_id"
    ));
    let exception = failure.route_exception();
    assert_eq!(
        exception.message,
        "service_account_id is immutable once set and cannot be changed via update."
    );
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.code, "400");
    let untouched = stored_user(pool, "u-2").await;
    assert!(
        untouched
            .metadata
            .expect("the metadata is stored")
            .contains("sa-1")
    );
    assert_eq!(untouched.alias, None);
}

async fn pinned_email_insert(
    pool: &Pool,
    caller: &CreateCaller,
    config: &Defaults,
    effects: &dyn UserUpdateEffects,
) {
    let secret = parse(r#"{"user_email":"secret-new@example.com","password":"N3w!Passw0rd"}"#);
    let secret_failure = execute(&secret, caller, config, None, effects)
        .await
        .expect_err("the inserted row cannot be audited, so the insert answers 400");
    assert!(audit_failure(&secret_failure));
    let secret_id = user_id_by_email(pool, "secret-new@example.com").await;
    assert_eq!(
        secret_id, "00000000-0000-4000-8000-000000000002",
        "the insert uses the id its constructor generates"
    );
    assert_eq!(
        stored_user(pool, &secret_id).await.password.as_deref(),
        Some("hashed"),
        "the requested password was hashed before the insert"
    );
    delete_user(pool, &secret_id).await;

    let insert = parse(r#"{"user_email":"brand-new@example.com","user_alias":"New"}"#);
    let failure = execute(&insert, caller, config, None, effects)
        .await
        .expect_err("the inserted row cannot be audited, so the insert answers 400");
    assert!(audit_failure(&failure));
    let inserted = user_id_by_email(pool, "brand-new@example.com").await;
    assert_eq!(
        inserted, "00000000-0000-4000-8000-000000000002",
        "the insert uses the id its constructor generates"
    );
    assert_eq!(
        stored_user(pool, &inserted).await.alias.as_deref(),
        Some("New")
    );
}

fn audit_failure(failure: &UserUpdateError) -> bool {
    matches!(
        failure,
        UserUpdateError::Plain(message) if message.as_str() == "the inserted row cannot be audited"
    )
}

#[tokio::test]
async fn postgres_failure_effects() {
    let (_fixture, pool, store) = harness().await;
    insert_user(&pool, "u-1", "one@example.com", "{}").await;
    insert_user(&pool, "u-2", "two@example.com", "{}").await;
    let effects = postgres_effects(Some(store));
    let caller = admin();
    let config = Defaults::default();

    let update = parse(
        r#"{"user_id":"u-2","max_parallel_requests":5000000000,"object_permission":{"mcp_servers":["github"]}}"#,
    );
    let failure = execute(&update, &caller, &config, None, &effects)
        .await
        .expect_err("the user write overflows the pinned column");
    let UserUpdateError::UserWrite(error) = &failure else {
        panic!("the overflowing column fails the user write");
    };
    assert!(
        matches!(error.as_ref(), KeyUserWriteError::Database { .. }),
        "the pinned int4 column rejects the value the column mapping accepts"
    );

    assert_eq!(
        permission_rows(&pool).await,
        1,
        "the permission row was written before the failed user write"
    );
    let stored = stored_user(&pool, "u-2").await;
    assert_eq!(stored.object_permission_id, None);
    assert_eq!(stored.max_parallel_requests, None);
}

async fn pinned_live_effects(pool: &Pool, effects: &mut PostgresUserUpdates) {
    let reread = effects
        .reread_user("u-1")
        .await
        .expect("the reread")
        .expect("the stored row");
    assert_eq!(reread.user_id, "u-1");

    insert_ui_sessions(pool).await;
    effects.sessions = Some(Arc::new(PostgresUiSessions {
        store: Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
    }));
    assert_eq!(
        effects
            .revoke_ui_sessions("u-1")
            .await
            .expect("the revocation"),
        2,
        "every UI session row of the user is revoked"
    );
    assert_eq!(
        remaining_sessions(pool, "u-1").await,
        0,
        "the revoked UI session rows are deleted"
    );
}

async fn insert_ui_sessions(pool: &Pool) {
    let client = pool.get().await.expect("a connection");
    client
        .execute(
            INSERT_UI_SESSIONS,
            &[
                &"sk-ui-session-1",
                &"u-1",
                &UI_TEAM_ID,
                &"{}",
                &"sk-ui-session-2",
            ],
        )
        .await
        .expect("the seeded UI sessions");
}

async fn remaining_sessions(pool: &Pool, user_id: &str) -> i64 {
    let client = pool.get().await.expect("a connection");
    client
        .query_one(
            r#"SELECT count(*) FROM "LiteLLM_VerificationToken" WHERE "user_id" = $1"#,
            &[&user_id],
        )
        .await
        .expect("the session count")
        .get(0)
}
