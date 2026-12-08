#![allow(
    clippy::too_many_lines,
    reason = "each name states one LiteLLM behavior and asserts it end to end"
)]

use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::member_row_write::Settings as MemberRowWriteSettings;
use betterlite_db::budget_permission_rows::OrganizationMembership;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::member::MemberBase;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::{Config as PgConfig, NoTls};

use super::error::{MemberError, MemberStoreError};
use super::fixtures::memory::MemoryMemberStore;
use super::fixtures::seed::{MemberFaults, MemberSeed};
use super::response::{
    add_response, delete_response, internal_error, unprocessable, update_response,
};
use super::service::add::add_members;
use super::service::delete::delete_members;
use super::service::update::update_members;
use super::service::{
    AddContext, AddedMembers, BudgetWriteMode, DeleteContext, MemberAccess, MemberAccessError,
    MemberBudgetWrite, MemberCaller, MemberDefaults, UpdateContext,
};
use super::store::DeletedMembership;
use super::store::postgres::PostgresMemberStore;
use crate::member_request_contracts::MemberContractError;
use crate::member_request_contracts::members::{
    OneOrMany, OrgMember, OrganizationMemberAddRequest, OrganizationMemberDeleteRequest,
    OrganizationMemberUpdateRequest,
};
use betterlite_models::decisions::Json;

fn member_caller(user_role: &str) -> MemberCaller {
    MemberCaller {
        user_id: Some(String::from("caller")),
        user_role: Some(user_role.to_owned()),
        admin_view: true,
    }
}

fn org_caller(user_role: &str) -> MemberCaller {
    MemberCaller {
        user_id: Some(String::from("caller")),
        user_role: Some(user_role.to_owned()),
        admin_view: false,
    }
}

fn member_defaults() -> MemberDefaults {
    MemberDefaults {
        settings: MemberRowWriteSettings::default(),
        params: None,
    }
}

fn seeded(seed: &str, faults: MemberFaults) -> MemoryMemberStore {
    let member_seed: MemberSeed = serde_json::from_str(seed).unwrap();
    MemoryMemberStore::seeded(&member_seed, faults).unwrap()
}

fn member(user_id: Option<&str>, user_email: Option<&str>, role: UserRole) -> OrgMember {
    OrgMember {
        base: MemberBase {
            user_id: user_id.map(str::to_owned),
            user_email: user_email.map(str::to_owned),
        },
        role,
    }
}

fn add_request(organization_id: &str, member: OrgMember) -> OrganizationMemberAddRequest {
    OrganizationMemberAddRequest {
        member: OneOrMany::One(member),
        organization_id: organization_id.to_owned(),
        max_budget_in_organization: None,
    }
}

fn base(
    user_id: Option<&str>,
    user_email: Option<&str>,
    organization_id: &str,
) -> OrganizationMemberDeleteRequest {
    OrganizationMemberDeleteRequest {
        user_id: user_id.map(str::to_owned),
        user_email: user_email.map(str::to_owned),
        organization_id: organization_id.to_owned(),
    }
}

fn update_request(
    base: OrganizationMemberDeleteRequest,
    role: Option<UserRole>,
    max_budget: Option<Decimal>,
) -> OrganizationMemberUpdateRequest {
    OrganizationMemberUpdateRequest {
        base,
        max_budget_in_organization: max_budget,
        role,
    }
}

async fn answered(response: Response) -> (StatusCode, String) {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn id_before_email() {
    let store = seeded(
        r#"{"organizations":["org-1"],"users":[
            {"user_id":"id-user","user_email":"id@example.com","user_role":"internal_user"},
            {"user_id":"email-user","user_email":"shared@example.com","user_role":"internal_user"}]}"#,
        MemberFaults::default(),
    );
    let defaults = member_defaults();
    let caller = member_caller("proxy_admin");
    let context = AddContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
        defaults: &defaults,
    };
    let by_id = member(
        Some("id-user"),
        Some("shared@example.com"),
        UserRole::InternalUser,
    );
    let added = add_members(&context, &add_request("org-1", by_id))
        .await
        .unwrap();
    assert_eq!(added.users.len(), 1);
    assert_eq!(added.users[0].user_id, "id-user");
    assert_eq!(added.memberships[0].user_id, "id-user");
    let snapshot = store.snapshot();
    assert_eq!(snapshot.users.len(), 2);
    assert_eq!(snapshot.memberships.len(), 1);

    // the id is absent, so the email row is used and no third user is created
    let by_email = member(
        Some("absent"),
        Some("shared@example.com"),
        UserRole::InternalUser,
    );
    let email_added = add_members(&context, &add_request("org-1", by_email))
        .await
        .unwrap();
    assert_eq!(email_added.users[0].user_id, "email-user");
    let after_email = store.snapshot();
    assert_eq!(after_email.users.len(), 2);
    assert_eq!(after_email.memberships.len(), 2);

    // a fresh id and email create the user row together with its membership
    let fresh = member(
        Some("fresh"),
        Some("fresh@example.com"),
        UserRole::InternalUser,
    );
    let fresh_added = add_members(&context, &add_request("org-1", fresh))
        .await
        .unwrap();
    assert_eq!(fresh_added.users[0].user_id, "fresh");
    assert_eq!(fresh_added.memberships[0].user_id, "fresh");
    assert_eq!(store.snapshot().users.len(), 3);

    // a second add of a user already in the organization hits the unique membership
    let duplicate = member(Some("id-user"), None, UserRole::InternalUser);
    let duplicate_error = add_members(&context, &add_request("org-1", duplicate))
        .await
        .unwrap_err();
    assert!(matches!(duplicate_error, MemberError::Storage(_)));

    // an organization that is not seeded is missing before any member resolution
    let unknown_org = member(Some("stray"), None, UserRole::InternalUser);
    let unknown_error = add_members(&context, &add_request("org-2", unknown_org))
        .await
        .unwrap_err();
    assert!(matches!(
        unknown_error,
        MemberError::OrganizationNotFound(_)
    ));
}

#[tokio::test]
async fn email_lookup_error() {
    let store = seeded(
        r#"{"organizations":["org-1"]}"#,
        MemberFaults {
            email_lookup_error: true,
            ..MemberFaults::default()
        },
    );
    let defaults = member_defaults();
    let caller = member_caller("proxy_admin");
    let context = AddContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
        defaults: &defaults,
    };
    let request = add_request(
        "org-1",
        member(None, Some("missing@example.com"), UserRole::InternalUser),
    );
    let (status, body) = answered(add_response(add_members(&context, &request).await)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("\"type\":\"auth_error\""));
    assert!(body.contains("\"param\":\"None\""));
    assert!(body.contains("\"code\":\"500\""));
    assert!(body.contains("Potential NON-Existent or Duplicate user email in DB"));
    let snapshot = store.snapshot();
    assert!(snapshot.users.is_empty());
    assert!(snapshot.memberships.is_empty());
}

#[tokio::test]
async fn email_row_length() {
    let store = seeded(
        r#"{"organizations":["org-1"],"users":[
            {"user_id":"dup-a","user_email":"dup@example.com"},
            {"user_id":"dup-b","user_email":"dup@example.com"}]}"#,
        MemberFaults::default(),
    );
    let defaults = member_defaults();
    let caller = member_caller("proxy_admin");
    let add_context = AddContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
        defaults: &defaults,
    };
    let request = add_request(
        "org-1",
        member(None, Some("dup@example.com"), UserRole::InternalUser),
    );
    let (status, body) = answered(add_response(add_members(&add_context, &request).await)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("Multiple users with this email found in db"));
    assert!(store.snapshot().memberships.is_empty());

    // the update path's shared email lookup answers find_member_if_email's own 400
    let update_context = UpdateContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
        budget: &store,
    };
    let lookup_request = update_request(base(None, Some("dup@example.com"), "org-1"), None, None);
    let (update_status, update_body) = answered(update_response(
        update_members(&update_context, &lookup_request).await,
    ))
    .await;
    assert_eq!(update_status, StatusCode::BAD_REQUEST);
    assert!(update_body.contains("Unique user not found for user_email=dup@example.com"));
}

#[tokio::test]
async fn missing_insert_result() {
    let store = seeded(
        r#"{"organizations":["org-1"]}"#,
        MemberFaults {
            insert_returns_none: true,
            ..MemberFaults::default()
        },
    );
    let defaults = member_defaults();
    let caller = member_caller("proxy_admin");
    let context = AddContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
        defaults: &defaults,
    };
    let request = add_request(
        "org-1",
        member(Some("new-user"), None, UserRole::InternalUser),
    );
    let (status, body) = answered(add_response(add_members(&context, &request).await)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("User does not exist in LiteLLM_UserTable."));
    let snapshot = store.snapshot();
    assert!(snapshot.users.is_empty());
    assert!(snapshot.memberships.is_empty());
}

#[tokio::test]
async fn missing_final_member() {
    let store = seeded(
        r#"{"organizations":["org-1"],"users":[{"user_id":"member","user_role":"internal_user"}],
            "memberships":[{"user_id":"member","organization_id":"org-1","user_role":"internal_user"}]}"#,
        MemberFaults {
            final_read_missing: true,
            ..MemberFaults::default()
        },
    );
    let caller = member_caller("proxy_admin");
    let context = UpdateContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
        budget: &store,
    };
    let request = update_request(
        base(Some("member"), None, "org-1"),
        Some(UserRole::OrgAdmin),
        None,
    );
    let (status, body) = answered(update_response(update_members(&context, &request).await)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("Member not found in organization=org-1 for user_id=member"));
    let snapshot = store.snapshot();
    assert_eq!(
        snapshot.memberships[0].user_role.as_deref(),
        Some("org_admin"),
        "the role write precedes the failed final read"
    );
}

#[tokio::test]
async fn membership_lookup_error() {
    let store = seeded(
        r#"{"organizations":["org-1"],"users":[{"user_id":"member","user_role":"internal_user"}],
            "memberships":[{"user_id":"member","organization_id":"org-1","user_role":"internal_user"}]}"#,
        MemberFaults {
            membership_lookup_error: true,
            ..MemberFaults::default()
        },
    );
    let caller = member_caller("proxy_admin");
    let context = UpdateContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
        budget: &store,
    };
    let _ = defaults;
    let request = update_request(
        base(Some("member"), None, "org-1"),
        Some(UserRole::OrgAdmin),
        None,
    );
    let (status, body) = answered(update_response(update_members(&context, &request).await)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains(
        "Error finding organization membership for user_id=member in organization=org-1:"
    ));
    let snapshot = store.snapshot();
    assert_eq!(
        snapshot.memberships[0].user_role.as_deref(),
        Some("internal_user")
    );
}

#[tokio::test]
async fn access_checks_every_caller() {
    let defaults = member_defaults();
    let caller = org_caller("org_admin");
    let invited = add_request(
        "org-1",
        member(Some("invited"), None, UserRole::InternalUser),
    );

    // a caller with no membership in the organization is denied everywhere
    let none = seeded(
        r#"{"organizations":["org-1"],"users":[{"user_id":"caller","user_role":"org_admin"}]}"#,
        MemberFaults::default(),
    );
    let add_context = AddContext {
        store: Some(&none),
        access: &none,
        caller: &caller,
        defaults: &defaults,
    };
    let (status, _body) = answered(add_response(add_members(&add_context, &invited).await)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let update_context = UpdateContext {
        store: Some(&none),
        access: &none,
        caller: &caller,
        budget: &none,
    };
    let patch = update_request(base(Some("target"), None, "org-1"), None, None);
    let (status, _body) = answered(update_response(
        update_members(&update_context, &patch).await,
    ))
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let delete_context = DeleteContext {
        store: Some(&none),
        access: &none,
        caller: &caller,
    };
    let gone = base(Some("target"), None, "org-1");
    let (status, _body) = answered(delete_response(
        delete_members(&delete_context, &gone).await,
    ))
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // an internal_user membership is not enough, and neither is another user's org_admin row
    let plain = seeded(
        r#"{"organizations":["org-1"],"users":[
            {"user_id":"caller","user_role":"internal_user"},
            {"user_id":"other","user_role":"org_admin"}],
            "memberships":[
            {"user_id":"caller","organization_id":"org-1","user_role":"internal_user"},
            {"user_id":"other","organization_id":"org-1","user_role":"org_admin"}]}"#,
        MemberFaults::default(),
    );
    let add_context = AddContext {
        store: Some(&plain),
        access: &plain,
        caller: &caller,
        defaults: &defaults,
    };
    let (status, _body) = answered(add_response(add_members(&add_context, &invited).await)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // org_admin of another organization does not reach this one
    let elsewhere = seeded(
        r#"{"organizations":["org-1","org-2"],"users":[{"user_id":"caller","user_role":"org_admin"}],
            "memberships":[{"user_id":"caller","organization_id":"org-2","user_role":"org_admin"}]}"#,
        MemberFaults::default(),
    );
    let add_context = AddContext {
        store: Some(&elsewhere),
        access: &elsewhere,
        caller: &caller,
        defaults: &defaults,
    };
    let (status, _body) = answered(add_response(add_members(&add_context, &invited).await)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // the organization's own org_admin passes
    let allowed = seeded(
        r#"{"organizations":["org-1"],"users":[{"user_id":"caller","user_role":"org_admin"}],
            "memberships":[{"user_id":"caller","organization_id":"org-1","user_role":"org_admin"}]}"#,
        MemberFaults::default(),
    );
    let add_context = AddContext {
        store: Some(&allowed),
        access: &allowed,
        caller: &caller,
        defaults: &defaults,
    };
    let added = add_members(&add_context, &invited).await.unwrap();
    assert_eq!(added.users[0].user_id, "invited");

    // a role patch on a plain member passes the same caller
    let members = seeded(
        r#"{"organizations":["org-1"],"users":[
            {"user_id":"caller","user_role":"org_admin"},
            {"user_id":"plain","user_role":"internal_user"}],
            "memberships":[
            {"user_id":"caller","organization_id":"org-1","user_role":"org_admin"},
            {"user_id":"plain","organization_id":"org-1","user_role":"internal_user"}]}"#,
        MemberFaults::default(),
    );
    let update_context = UpdateContext {
        store: Some(&members),
        access: &members,
        caller: &caller,
        budget: &members,
    };
    let promote = update_request(
        base(Some("plain"), None, "org-1"),
        Some(UserRole::OrgAdmin),
        None,
    );
    let promoted = update_members(&update_context, &promote).await.unwrap();
    assert_eq!(promoted.user_role.as_deref(), Some("org_admin"));

    // a global proxy_admin target is out of reach even for the organization's org_admin
    let admins = seeded(
        r#"{"organizations":["org-1"],"users":[
            {"user_id":"caller","user_role":"org_admin"},
            {"user_id":"root","user_role":"proxy_admin"}],
            "memberships":[
            {"user_id":"caller","organization_id":"org-1","user_role":"org_admin"},
            {"user_id":"root","organization_id":"org-1","user_role":"org_admin"}]}"#,
        MemberFaults::default(),
    );
    let update_context = UpdateContext {
        store: Some(&admins),
        access: &admins,
        caller: &caller,
        budget: &admins,
    };
    let demote = update_request(
        base(Some("root"), None, "org-1"),
        Some(UserRole::InternalUser),
        None,
    );
    let (status, body) = answered(update_response(
        update_members(&update_context, &demote).await,
    ))
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("Only PROXY_ADMIN may modify"));
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Database {
    store: Arc<PostgresStore>,
    fixture: PostgresFixture,
}

impl Database {
    async fn provision() -> Self {
        let url = Environment::parse_from(["organization-members-postgres-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the migration text");
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("the database fixture");
        let config: PgConfig = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the database url");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(4)
            .build()
            .expect("the database pool");
        Self {
            store: Arc::new(PostgresStore { pool: Some(pool) }),
            fixture,
        }
    }

    async fn execute(&self, sql: &str) {
        self.store
            .session()
            .await
            .unwrap()
            .batch_execute(sql)
            .await
            .unwrap();
    }

    async fn close(self) {
        let Self { store, fixture } = self;
        if let Some(pool) = store.pool.as_ref() {
            pool.close();
        }
        fixture.close_async().await.unwrap();
    }
}

async fn count(database: &Database, sql: &str) -> i64 {
    let client = database.store.session().await.unwrap();
    client.query_one(sql, &[]).await.unwrap().get(0)
}

async fn membership_stamp(database: &Database, user_id: &str) -> String {
    let client = database.store.session().await.unwrap();
    let sql = format!(
        r#"SELECT to_char("updated_at", 'YYYY-MM-DD HH24:MI:SS.US') FROM "LiteLLM_OrganizationMembership" WHERE "user_id"='{user_id}'"#
    );
    client.query_one(&sql, &[]).await.unwrap().get(0)
}

struct AllowAccess;

#[async_trait]
impl MemberAccess for AllowAccess {
    async fn verify(
        &self,
        _organization_id: &str,
        _caller: &MemberCaller,
    ) -> Result<(), MemberAccessError> {
        Ok(())
    }
}

struct DatabaseBudget<'store> {
    store: &'store PostgresStore,
}

const INSERT_BUDGET_SQL: &str = r#"INSERT INTO "LiteLLM_BudgetTable" ("budget_id","max_budget","created_by","updated_by") VALUES ($1,$2,'member','member')"#;
const UPDATE_BUDGET_SQL: &str = r#"UPDATE "LiteLLM_BudgetTable" SET "max_budget"=$2,"updated_at"=CURRENT_TIMESTAMP WHERE "budget_id"=$1"#;

#[async_trait]
impl MemberBudgetWrite for DatabaseBudget<'_> {
    async fn write(
        &self,
        mode: BudgetWriteMode,
        budget_id: &str,
        max_budget: Decimal,
    ) -> Result<(), MemberError> {
        let amount = max_budget.to_f64().expect("a finite budget");
        let client = self
            .store
            .session()
            .await
            .map_err(MemberStoreError::Query)?;
        let sql = match mode {
            BudgetWriteMode::Create => INSERT_BUDGET_SQL,
            BudgetWriteMode::Update => UPDATE_BUDGET_SQL,
        };
        client
            .execute(sql, &[&budget_id, &amount])
            .await
            .map_err(|driver| MemberStoreError::Query(backend::<Infallible>(driver)))?;
        Ok(())
    }
}

async fn add(
    database: &Database,
    request: &OrganizationMemberAddRequest,
    caller: &MemberCaller,
    defaults: &MemberDefaults,
) -> Result<AddedMembers, MemberError> {
    let table_store = PostgresMemberStore::new(database.store.as_ref());
    let access = AllowAccess;
    let context = AddContext {
        store: Some(&table_store),
        access: &access,
        caller,
        defaults,
    };
    add_members(&context, request).await
}

async fn update(
    database: &Database,
    request: &OrganizationMemberUpdateRequest,
    caller: &MemberCaller,
) -> Result<OrganizationMembership, MemberError> {
    let table_store = PostgresMemberStore::new(database.store.as_ref());
    let budget = DatabaseBudget {
        store: database.store.as_ref(),
    };
    let access = AllowAccess;
    let context = UpdateContext {
        store: Some(&table_store),
        access: &access,
        caller,
        budget: &budget,
    };
    update_members(&context, request).await
}

async fn delete(
    database: &Database,
    request: &OrganizationMemberDeleteRequest,
    caller: &MemberCaller,
) -> Result<DeletedMembership, MemberError> {
    let table_store = PostgresMemberStore::new(database.store.as_ref());
    let access = AllowAccess;
    let context = DeleteContext {
        store: Some(&table_store),
        access: &access,
        caller,
    };
    delete_members(&context, request).await
}

const PINNED_SEED: &str = r#"
INSERT INTO "LiteLLM_BudgetTable" ("budget_id","max_budget","created_by","updated_by") VALUES
    ('org-budget', 100.0, 'seed', 'seed'),
    ('old-budget', 10.0, 'seed', 'seed');
INSERT INTO "LiteLLM_OrganizationTable"
    ("organization_id","organization_alias","budget_id","created_by","updated_by") VALUES
    ('org-1', 'org one', 'org-budget', 'seed', 'seed');
INSERT INTO "LiteLLM_UserTable" ("user_id","user_role","user_email") VALUES
    ('id-user', 'internal_user', 'id@example.com'),
    ('email-user', 'internal_user', 'shared@example.com'),
    ('root-user', 'proxy_admin', NULL);
INSERT INTO "LiteLLM_OrganizationMembership" ("user_id","organization_id","user_role","budget_id") VALUES
    ('email-user', 'org-1', 'internal_user', 'old-budget'),
    ('root-user', 'org-1', 'org_admin', NULL);
"#;

#[tokio::test]
async fn postgres_pinned_rows() {
    let database = Database::provision().await;
    database.execute(PINNED_SEED).await;
    let defaults = member_defaults();
    let caller = member_caller("proxy_admin");

    // id/email precedence: the id row wins and the shared email creates nothing
    let by_id_request = add_request(
        "org-1",
        member(
            Some("id-user"),
            Some("shared@example.com"),
            UserRole::InternalUser,
        ),
    );
    let added_by_id = add(&database, &by_id_request, &caller, &defaults)
        .await
        .unwrap();
    assert_eq!(added_by_id.users[0].user_id, "id-user");
    assert_eq!(added_by_id.memberships[0].user_id, "id-user");
    let shared = count(
        &database,
        r#"SELECT count(*) FROM "LiteLLM_UserTable" WHERE "user_email"='shared@example.com'"#,
    )
    .await;
    assert_eq!(shared, 1);

    // a missing id and email creates the user with B1227's internal-user defaults
    let new_user_request = add_request(
        "org-1",
        member(
            Some("new-user"),
            Some("new@example.com"),
            UserRole::InternalUser,
        ),
    );
    let added_new_user = add(&database, &new_user_request, &caller, &defaults)
        .await
        .unwrap();
    assert_eq!(added_new_user.users[0].user_id, "new-user");
    let client = database.store.session().await.unwrap();
    let new_user_row = client
        .query_one(
            r#"SELECT "user_role","user_email","max_budget","spend","models" FROM "LiteLLM_UserTable" WHERE "user_id"='new-user'"#,
            &[],
        )
        .await
        .unwrap();
    let new_user_role: Option<String> = new_user_row.get(0);
    let new_user_email: Option<String> = new_user_row.get(1);
    let new_user_budget: Option<f64> = new_user_row.get(2);
    let new_user_spend: f64 = new_user_row.get(3);
    let new_user_models: Option<Vec<String>> = new_user_row.get(4);
    assert_eq!(new_user_role.as_deref(), Some("internal_user"));
    assert_eq!(new_user_email.as_deref(), Some("new@example.com"));
    assert!(new_user_budget.is_none());
    assert!(new_user_spend.total_cmp(&0.0).is_eq());
    assert_eq!(new_user_models, Some(Vec::new()));

    // an empty list answers empty lists and creates nothing
    let empty_request = OrganizationMemberAddRequest {
        member: OneOrMany::Many(Vec::new()),
        organization_id: String::from("org-1"),
        max_budget_in_organization: None,
    };
    let added_empty = add(&database, &empty_request, &caller, &defaults)
        .await
        .unwrap();
    assert!(added_empty.users.is_empty());
    assert!(added_empty.memberships.is_empty());

    // a list answers in input order and its max_budget_in_organization is ignored
    let list_request = OrganizationMemberAddRequest {
        member: OneOrMany::Many(vec![
            member(Some("list-a"), None, UserRole::InternalUser),
            member(Some("list-b"), None, UserRole::OrgAdmin),
        ]),
        organization_id: String::from("org-1"),
        max_budget_in_organization: Some(Decimal::new(55, 0)),
    };
    let added_list = add(&database, &list_request, &caller, &defaults)
        .await
        .unwrap();
    let ids: Vec<&str> = added_list
        .users
        .iter()
        .map(|user| user.user_id.as_str())
        .collect();
    assert_eq!(ids, vec!["list-a", "list-b"]);
    let roles: Vec<Option<&str>> = added_list
        .memberships
        .iter()
        .map(|membership| membership.user_role.as_deref())
        .collect();
    assert_eq!(roles, vec![Some("internal_user"), Some("org_admin")]);
    assert!(
        added_list
            .memberships
            .iter()
            .all(|membership| membership.budget_id.is_none())
    );
    let ignored = count(
        &database,
        r#"SELECT count(*) FROM "LiteLLM_BudgetTable" WHERE "max_budget"=55::double precision"#,
    )
    .await;
    assert_eq!(ignored, 0);

    // a patch with neither field writes nothing, so updated_at stays as it was
    let before = membership_stamp(&database, "list-b").await;
    let noop_request = update_request(base(Some("list-b"), None, "org-1"), None, None);
    let noop_updated = update(&database, &noop_request, &caller).await.unwrap();
    assert_eq!(noop_updated.user_role.as_deref(), Some("org_admin"));
    assert!(noop_updated.budget_id.is_none());
    assert_eq!(membership_stamp(&database, "list-b").await, before);

    // deleting the only org_admin succeeds: there is no last-admin guard
    let delete_admin_request = base(Some("list-b"), None, "org-1");
    let deleted_admin = delete(&database, &delete_admin_request, &caller)
        .await
        .unwrap();
    assert_eq!(deleted_admin.user_id, "list-b");
    assert_eq!(deleted_admin.user_role.as_deref(), Some("org_admin"));
    assert!(deleted_admin.user.is_none());
    assert!(deleted_admin.organization.is_none());
    assert!(deleted_admin.litellm_budget_table.is_none());
    assert_eq!(
        count(
            &database,
            r#"SELECT count(*) FROM "LiteLLM_UserTable" WHERE "user_id"='list-b'"#
        )
        .await,
        1
    );

    // a role-only patch leaves the membership unlinked to a budget
    let role_request = update_request(
        base(Some("list-a"), None, "org-1"),
        Some(UserRole::OrgAdmin),
        None,
    );
    let role_updated = update(&database, &role_request, &caller).await.unwrap();
    assert_eq!(role_updated.user_role.as_deref(), Some("org_admin"));
    assert!(role_updated.budget_id.is_none());
    assert!(role_updated.litellm_budget_table.is_none());

    // a patched budget with no budget_id creates one and links it
    let new_budget_request = update_request(
        base(Some("list-a"), None, "org-1"),
        None,
        Some(Decimal::new(125, 1)),
    );
    let new_budget_updated = update(&database, &new_budget_request, &caller)
        .await
        .unwrap();
    let budget_id = new_budget_updated
        .budget_id
        .clone()
        .expect("the new budget id");
    let new_budget = new_budget_updated
        .litellm_budget_table
        .expect("the budget row");
    assert_eq!(new_budget.budget_id.as_deref(), Some(budget_id.as_str()));
    assert_eq!(new_budget.max_budget, Some(Decimal::new(125, 1)));

    // the next patch updates that same budget row
    let existing_budget_request = update_request(
        base(Some("list-a"), None, "org-1"),
        None,
        Some(Decimal::new(20, 0)),
    );
    let existing_budget_updated = update(&database, &existing_budget_request, &caller)
        .await
        .unwrap();
    assert_eq!(
        existing_budget_updated.budget_id.as_deref(),
        Some(budget_id.as_str())
    );
    assert_eq!(
        existing_budget_updated
            .litellm_budget_table
            .expect("the budget row")
            .max_budget,
        Some(Decimal::new(20, 0))
    );

    // zero is a budget like any other
    let zero_budget_request = update_request(
        base(Some("list-a"), None, "org-1"),
        None,
        Some(Decimal::ZERO),
    );
    let zero_budget_updated = update(&database, &zero_budget_request, &caller)
        .await
        .unwrap();
    assert_eq!(
        zero_budget_updated
            .litellm_budget_table
            .expect("the budget row")
            .max_budget,
        Some(Decimal::ZERO)
    );

    // deleting by email removes only the membership and keeps the user and budgets
    let delete_email_request = base(None, Some("new@example.com"), "org-1");
    let deleted_member = delete(&database, &delete_email_request, &caller)
        .await
        .unwrap();
    assert_eq!(deleted_member.user_id, "new-user");
    assert_eq!(
        count(
            &database,
            r#"SELECT count(*) FROM "LiteLLM_UserTable" WHERE "user_id"='new-user'"#
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &database,
            r#"SELECT count(*) FROM "LiteLLM_OrganizationMembership" WHERE "user_id"='new-user'"#
        )
        .await,
        0
    );
    let linked = count(
        &database,
        &format!(r#"SELECT count(*) FROM "LiteLLM_BudgetTable" WHERE "budget_id"='{budget_id}'"#),
    )
    .await;
    assert_eq!(linked, 1);

    // an organization missing from the table is a 404 for add
    let missing_org = add(
        &database,
        &add_request(
            "org-missing",
            member(Some("gone"), None, UserRole::InternalUser),
        ),
        &caller,
        &defaults,
    )
    .await
    .unwrap_err();
    assert!(matches!(missing_org, MemberError::OrganizationNotFound(_)));

    // a global proxy_admin target needs a proxy_admin caller
    let guard_caller = member_caller("org_admin");
    let demote = update_request(
        base(Some("root-user"), None, "org-1"),
        Some(UserRole::InternalUser),
        None,
    );
    let guard_error = update(&database, &demote, &guard_caller).await.unwrap_err();
    assert!(matches!(guard_error, MemberError::GlobalAdminProtected));

    database.close().await;
}

const FAILURE_SEED: &str = r#"
INSERT INTO "LiteLLM_BudgetTable" ("budget_id","created_by","updated_by") VALUES
    ('org-a-budget', 'seed', 'seed'),
    ('org-b-budget', 'seed', 'seed'),
    ('org-c-budget', 'seed', 'seed');
INSERT INTO "LiteLLM_OrganizationTable"
    ("organization_id","organization_alias","budget_id","created_by","updated_by") VALUES
    ('org-a', 'a', 'org-a-budget', 'seed', 'seed'),
    ('org-b', 'b', 'org-b-budget', 'seed', 'seed'),
    ('org-c', 'c', 'org-c-budget', 'seed', 'seed');
INSERT INTO "LiteLLM_UserTable" ("user_id","user_role") VALUES ('c-user', 'internal_user');
INSERT INTO "LiteLLM_OrganizationMembership" ("user_id","organization_id","user_role") VALUES
    ('c-user', 'org-c', 'internal_user');
"#;

const FAIL_ANY_INSERT: &str = r#"
CREATE FUNCTION fail_any_membership_insert() RETURNS trigger LANGUAGE plpgsql AS
$$ BEGIN RAISE EXCEPTION 'membership insert blocked'; END $$;
CREATE TRIGGER fail_any_membership_insert BEFORE INSERT ON "LiteLLM_OrganizationMembership"
    FOR EACH ROW EXECUTE FUNCTION fail_any_membership_insert();
"#;

const FAIL_SECOND_INSERT: &str = r#"
CREATE FUNCTION fail_second_membership() RETURNS trigger LANGUAGE plpgsql AS
$$ BEGIN IF NEW."user_id" = 'b-second' THEN RAISE EXCEPTION 'second membership blocked'; END IF; RETURN NEW; END $$;
CREATE TRIGGER fail_second_membership BEFORE INSERT ON "LiteLLM_OrganizationMembership"
    FOR EACH ROW EXECUTE FUNCTION fail_second_membership();
"#;

const FAIL_BUDGET_LINK: &str = r#"
CREATE FUNCTION fail_budget_link() RETURNS trigger LANGUAGE plpgsql AS
$$ BEGIN IF NEW."budget_id" IS DISTINCT FROM OLD."budget_id" THEN RAISE EXCEPTION 'budget link blocked'; END IF; RETURN NEW; END $$;
CREATE TRIGGER fail_budget_link BEFORE UPDATE ON "LiteLLM_OrganizationMembership"
    FOR EACH ROW EXECUTE FUNCTION fail_budget_link();
"#;

const DROP_ANY_INSERT: &str =
    r#"DROP TRIGGER fail_any_membership_insert ON "LiteLLM_OrganizationMembership""#;
const DROP_SECOND_INSERT: &str =
    r#"DROP TRIGGER fail_second_membership ON "LiteLLM_OrganizationMembership""#;
const DROP_BUDGET_LINK: &str =
    r#"DROP TRIGGER fail_budget_link ON "LiteLLM_OrganizationMembership""#;

#[tokio::test]
async fn postgres_failure_effects() {
    let database = Database::provision().await;
    database.execute(FAILURE_SEED).await;
    let defaults = member_defaults();
    let caller = member_caller("proxy_admin");

    // the user insert survives the failed membership write
    database.execute(FAIL_ANY_INSERT).await;
    let first_request = add_request("org-a", member(Some("a-new"), None, UserRole::InternalUser));
    let first_error = add(&database, &first_request, &caller, &defaults)
        .await
        .unwrap_err();
    assert!(matches!(first_error, MemberError::Storage(_)));
    assert_eq!(
        count(
            &database,
            r#"SELECT count(*) FROM "LiteLLM_UserTable" WHERE "user_id"='a-new'"#
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &database,
            r#"SELECT count(*) FROM "LiteLLM_OrganizationMembership" WHERE "user_id"='a-new'"#
        )
        .await,
        0
    );
    database.execute(DROP_ANY_INSERT).await;

    // the first member's write survives the second member's failure
    database.execute(FAIL_SECOND_INSERT).await;
    let second_request = OrganizationMemberAddRequest {
        member: OneOrMany::Many(vec![
            member(Some("b-first"), None, UserRole::InternalUser),
            member(Some("b-second"), None, UserRole::InternalUser),
        ]),
        organization_id: String::from("org-b"),
        max_budget_in_organization: None,
    };
    let second_error = add(&database, &second_request, &caller, &defaults)
        .await
        .unwrap_err();
    assert!(matches!(second_error, MemberError::Storage(_)));
    for user_id in ["b-first", "b-second"] {
        assert_eq!(
            count(
                &database,
                &format!(r#"SELECT count(*) FROM "LiteLLM_UserTable" WHERE "user_id"='{user_id}'"#),
            )
            .await,
            1
        );
    }
    assert_eq!(
        count(
            &database,
            r#"SELECT count(*) FROM "LiteLLM_OrganizationMembership" WHERE "user_id"='b-first'"#
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &database,
            r#"SELECT count(*) FROM "LiteLLM_OrganizationMembership" WHERE "user_id"='b-second'"#
        )
        .await,
        0
    );
    database.execute(DROP_SECOND_INSERT).await;

    // the role write and the budget row survive the failed membership link
    database.execute(FAIL_BUDGET_LINK).await;
    let link_request = update_request(
        base(Some("c-user"), None, "org-c"),
        Some(UserRole::OrgAdmin),
        Some(Decimal::new(9, 0)),
    );
    let link_error = update(&database, &link_request, &caller).await.unwrap_err();
    assert!(matches!(link_error, MemberError::Storage(_)));
    let client = database.store.session().await.unwrap();
    let link_row = client
        .query_one(
            r#"SELECT "user_role","budget_id" FROM "LiteLLM_OrganizationMembership" WHERE "user_id"='c-user'"#,
            &[],
        )
        .await
        .unwrap();
    let link_role: Option<String> = link_row.get(0);
    let link_budget_id: Option<String> = link_row.get(1);
    assert_eq!(link_role.as_deref(), Some("org_admin"));
    assert!(link_budget_id.is_none());
    let budget_row = client
        .query_one(
            r#"SELECT count(*), max("max_budget") FROM "LiteLLM_BudgetTable" WHERE "created_by"='member'"#,
            &[],
        )
        .await
        .unwrap();
    let budgets: i64 = budget_row.get(0);
    let amount: Option<f64> = budget_row.get(1);
    assert_eq!(budgets, 1);
    assert!(amount.expect("the created budget").total_cmp(&9.0).is_eq());
    let user_role: Option<String> = client
        .query_one(
            r#"SELECT "user_role" FROM "LiteLLM_UserTable" WHERE "user_id"='c-user'"#,
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(user_role.as_deref(), Some("internal_user"));
    database.execute(DROP_BUDGET_LINK).await;

    database.close().await;
}

#[tokio::test]
async fn response_bodies_project_the_rows() {
    let store = seeded(
        r#"{"organizations":["org-1"],"users":[
            {"user_id":"other","user_role":"internal_user"},
            {"user_id":"member","user_role":"internal_user"},
            {"user_id":"member-2","user_role":"internal_user"}],
            "memberships":[
            {"user_id":"other","organization_id":"org-1","user_role":"internal_user"},
            {"user_id":"member","organization_id":"org-1","user_role":"internal_user","budget_id":"budget-1"},
            {"user_id":"member-2","organization_id":"org-1","user_role":"internal_user"}],
            "budgets":[
            {"budget_id":"budget-1","max_budget":4.5,"allowed_models":[]},
            {"budget_id":"budget-2","max_budget":7.0,"allowed_models":[]}]}"#,
        MemberFaults::default(),
    );
    let caller = member_caller("proxy_admin");
    let context = UpdateContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
        budget: &store,
    };
    let role_request = update_request(
        base(Some("member"), None, "org-1"),
        Some(UserRole::OrgAdmin),
        None,
    );
    let updated = update_members(&context, &role_request).await.unwrap();
    let (status, body) = answered(update_response(Ok(updated))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#""user_id":"member""#));
    assert!(body.contains(r#""user_role":"org_admin""#));
    assert!(body.contains(r#""created_at":"2026-01-01T00:00:00""#));
    assert!(body.contains(r#""litellm_budget_table":{"budget_id":"budget-1""#));
    assert!(body.contains(r#""max_budget":4.5"#));
    assert!(body.contains(r#""allowed_models":[]"#));

    // the linked budget row is overwritten, and its own id is echoed back
    let budget_request = update_request(
        base(Some("member"), None, "org-1"),
        None,
        Some(Decimal::new(9, 0)),
    );
    let budget_updated = update_members(&context, &budget_request).await.unwrap();
    assert_eq!(budget_updated.budget_id.as_deref(), Some("budget-1"));
    assert_eq!(
        budget_updated
            .litellm_budget_table
            .as_ref()
            .expect("the budget row")
            .max_budget,
        Some(Decimal::new(9, 0))
    );
    let (status, body) = answered(update_response(Ok(budget_updated))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#""max_budget":9.0"#));

    // a rejected budget leaves the linked row alone
    let negative_request = update_request(
        base(Some("member"), None, "org-1"),
        None,
        Some(Decimal::new(-1, 0)),
    );
    let negative = update_members(&context, &negative_request)
        .await
        .unwrap_err();
    assert!(matches!(negative, MemberError::Budget(_)));

    // a member with no budget gets a new row and the link to it
    let create_request = update_request(
        base(Some("member-2"), None, "org-1"),
        None,
        Some(Decimal::new(3, 0)),
    );
    let created = update_members(&context, &create_request).await.unwrap();
    let created_budget = created
        .litellm_budget_table
        .as_ref()
        .expect("the created budget");
    assert_eq!(
        created.budget_id.as_deref(),
        created_budget.budget_id.as_deref()
    );
    assert_eq!(created_budget.max_budget, Some(Decimal::new(3, 0)));
    assert_eq!(created_budget.allowed_models, Some(Vec::new()));
    let (status, body) = answered(update_response(Ok(created))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains(r#""budget_id":null"#));

    let delete_context = DeleteContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
    };
    let deleted = delete_members(&delete_context, &base(Some("member"), None, "org-1"))
        .await
        .unwrap();
    let (status, body) = answered(delete_response(Ok(deleted))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#""user_id":"member""#));
    assert!(body.contains(r#""organization_id":"org-1""#));

    let (status, body) = answered(internal_error()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains(r#""type":"internal_server_error""#));

    let parse_error = serde_json::from_str::<Json>("not json").unwrap_err();
    let (status, body) = answered(unprocessable(&MemberContractError::from(parse_error))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains(r#""detail""#));
}

#[tokio::test]
async fn delete_missing_membership_answers_internal_error() {
    let store = seeded(
        r#"{"organizations":["org-1"],"users":[{"user_id":"member","user_role":"internal_user"}]}"#,
        MemberFaults::default(),
    );
    let caller = member_caller("proxy_admin");
    let context = DeleteContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
    };
    let missing = delete_members(&context, &base(Some("member"), None, "org-1"))
        .await
        .unwrap_err();
    assert!(matches!(missing, MemberError::Storage(_)));
    let (status, body) = answered(delete_response(Err(missing))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains(r#""message":"Internal server error""#));
    assert!(body.contains(r#""type":"internal_server_error""#));
}
