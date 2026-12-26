use std::sync::Arc;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret, SecretString};
use tokio_postgres::NoTls;

use crate::user_info::source::UserInfoStore as _;
use crate::user_info::source::postgres::PostgresUserInfoStore;

// One admin's four tables: a user with object permission, two keys (one UI session), and their team.
const SEED: &str = r#"
INSERT INTO "LiteLLM_ObjectPermissionTable" ("object_permission_id", "mcp_servers") VALUES ('op-1', ARRAY['server-a']);
INSERT INTO "LiteLLM_UserTable" ("user_id", "teams", "models", "metadata", "spend", "password", "object_permission_id")
    VALUES ('u1', ARRAY['t1'], ARRAY['gpt-4'], '{"team":"core"}'::jsonb, 1.5, 's3cret', 'op-1');
INSERT INTO "LiteLLM_UserTable" ("user_id") VALUES ('u2');
INSERT INTO "LiteLLM_VerificationToken" ("token", "user_id", "team_id", "models")
    VALUES ('hash-1', 'u1', 't1', ARRAY[]::TEXT[]),
           ('hash-ui', 'u1', 'litellm-dashboard', ARRAY[]::TEXT[]),
           ('hash-null', 'u2', NULL, NULL);
INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias", "admins", "members", "members_with_roles", "models")
    VALUES ('t1', 'alpha', ARRAY['u1'], ARRAY['u1'], '[{"user_id":"u1","role":"admin"}]'::jsonb, ARRAY[]::TEXT[]);
"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[tokio::test]
async fn postgres_reads_the_user_info_sources() {
    let url = Environment::parse_from(["user-info-postgres-tests"])
        .url
        .filter(|url| !url.is_empty())
        .map(SecretString::from);
    let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the migration text");
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .expect("the database fixture");
    let config = fixture
        .options
        .url
        .expose_secret()
        .parse()
        .expect("the database url");
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(1)
        .build()
        .expect("the database pool");
    let store = PostgresStore {
        pool: Some(pool.clone()),
    };
    // the pool holds one connection; release it before the store asks for its own
    let client = pool.get().await.expect("a pooled client");
    client.batch_execute(SEED).await.expect("the fixture rows");
    drop(client);
    let table = PostgresUserInfoStore {
        stores: RoutedStores::writer_only(Arc::new(store)),
    };
    let found = table
        .user("u1")
        .await
        .expect("the user reads")
        .expect("the row exists");
    assert_eq!(found.teams, vec![String::from("t1")]);
    assert!(matches!(
        found.models.as_slice(),
        [JsonData::String(name)] if name == "gpt-4"
    ));
    assert!(found.password.is_some());
    // find_unique's include answers an empty relation as a list, never null
    assert!(
        found
            .organization_memberships
            .as_ref()
            .is_some_and(Vec::is_empty)
    );
    assert!(
        table
            .user("missing")
            .await
            .expect("the user read")
            .is_none()
    );
    let with_permission = table
        .user_with_object_permission("u1")
        .await
        .expect("the include read")
        .expect("the row exists");
    let permission = with_permission
        .object_permission
        .expect("the included object permission");
    assert_eq!(permission.object_permission_id, "op-1");
    let keys = table.keys("u1").await.expect("the keys read");
    let tokens: Vec<&str> = keys
        .iter()
        .filter_map(|key| key.token.as_ref())
        .map(ExposeSecret::expose_secret)
        .collect();
    assert_eq!(tokens.len(), 2);
    assert!(tokens.contains(&"hash-1"));
    assert!(tokens.contains(&"hash-ui"));
    let teams = table
        .teams(&[String::from("t1")])
        .await
        .expect("the teams read");
    assert_eq!(teams.len(), 1);
    assert_eq!(teams[0].fields.base.team_alias.as_deref(), Some("alpha"));
    assert_eq!(teams[0].fields.base.members_with_roles.len(), 1);
    let rows = table.admin_rows().await.expect("the admin rows read");
    assert_eq!(rows.teams.len(), 1);
    assert_eq!(rows.keys.len(), 2);
    let null_models = rows
        .keys
        .iter()
        .find(|key| {
            key.token
                .as_ref()
                .is_some_and(|token| token.expose_secret() == "hash-null")
        })
        .expect("the null-models key is in the admin rows");
    assert!(null_models.models.is_empty());
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}
