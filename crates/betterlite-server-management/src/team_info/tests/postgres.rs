use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTableFull};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::aliases::ModelAliases;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::team_info::NoSpendCache;
use crate::team_info::response::MemberBudgetSource;
use crate::team_info::source::postgres::PostgresTeamInfoStore;
use crate::team_info::source::{TeamInfoStore, TeamInfoStoreError, UserRow};

use super::support::{Call, OrgRolesFake, access, auth, member_triples, run_store, settings};

const HYDRATION_SEED: &str = r#"
INSERT INTO "LiteLLM_TeamTable" (team_id, members_with_roles) VALUES
    ('t1', '[{"user_id":"u2","role":"user"},{"user_id":"u1","role":"admin"},{"user_id":"u2","role":"user"}]'::jsonb);
INSERT INTO "LiteLLM_UserTable" (user_id, user_email, user_alias) VALUES
    ('u1', 'one@example.com', 'One'),
    ('u2', 'two@example.com', 'Two'),
    ('u3', 'three@example.com', 'Three');
"#;

const BUDGET_SEED: &str = r#"
INSERT INTO "LiteLLM_TeamTable" (team_id, members_with_roles, metadata) VALUES
    ('t1', '[]'::jsonb, '{"team_member_budget_id":"missing"}'::jsonb),
    ('t2', '[]'::jsonb, '{"team_member_budget_id":"b2"}'::jsonb);
INSERT INTO "LiteLLM_BudgetTable" (budget_id, created_by, updated_by) VALUES ('b2', 'test', 'test');
INSERT INTO "LiteLLM_TeamMembership" (user_id, team_id) VALUES ('u1', 't1');
INSERT INTO "LiteLLM_TeamMembership" (user_id, team_id, budget_id) VALUES ('u2', 't2', 'b2');
"#;

const KEY_TEAM_SEED: &str = r#"
INSERT INTO "LiteLLM_VerificationToken" (token, team_id, key_alias, spend, expires, models) VALUES
    ('tok-zz', 't1', 'later', 2, NULL, ARRAY[]::text[]),
    ('tok-aa', 't1', 'first', 1, NULL, ARRAY[]::text[]),
    ('tok-expired', 't1', 'expired', 0, TIMESTAMP '2000-01-01 00:00:00', ARRAY[]::text[]),
    ('tok-other', 't2', 'other', 3, NULL, ARRAY[]::text[]);
"#;

const ACCESS_GROUP_SEED: &str = r#"
INSERT INTO "LiteLLM_AccessGroupTable"
    (access_group_id, access_group_name, access_model_names, access_mcp_server_ids, access_agent_ids) VALUES
    ('ag-two', 'Group Two', ARRAY['gpt-4']::text[], ARRAY['mcp-1']::text[], ARRAY['agent-1']::text[]),
    ('ag-unused', 'Group Unused', ARRAY['gpt-5']::text[], ARRAY[]::text[], ARRAY[]::text[]);
"#;

// the JSONB columns team creation and member writes store as serialized text
const ENCODED_JSON_SEED: &str = r#"
INSERT INTO "LiteLLM_TeamTable"
    (team_id, metadata, model_spend, model_max_budget, router_settings, budget_limits, members_with_roles) VALUES
    ('t1', to_jsonb('{"cost_center":"Ops"}'::text), to_jsonb('{"gpt-4":1.5}'::text),
     to_jsonb('{"gpt-4":{"budget_limit":2.5,"time_period":"7d"}}'::text),
     to_jsonb('{"num_retries":2}'::text), to_jsonb('[{"budget_duration":"7d","max_budget":10}]'::text),
     to_jsonb('[{"user_id":"u1","role":"admin"}]'::text));
"#;

// model aliases are stored as json.dumps text, the shape team_org_move::model_table writes
const MODEL_ALIAS_SEED: &str = r#"
INSERT INTO "LiteLLM_ModelTable" (id, aliases, created_by, updated_by) VALUES
    (7, to_jsonb('{"fast":"gpt-4o"}'::text), 'owner', 'owner');
INSERT INTO "LiteLLM_TeamTable" (team_id, model_id, members_with_roles) VALUES ('t1', 7, '[]'::jsonb);
"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Fixture {
    postgres: PostgresFixture,
    store: PostgresStore,
    availability: Availability,
}

impl Fixture {
    async fn start(seed: &str) -> Self {
        let url = Environment::parse_from(["team-info-tests"])
            .url
            .map(SecretString::from);
        let statements =
            catalog_statements(&PACKAGED_CATALOGS).expect("the packaged catalog parses");
        let postgres = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("the fixture database starts");
        let manager = Manager::new(
            postgres
                .options
                .url
                .expose_secret()
                .parse()
                .expect("the fixture URL parses"),
            NoTls,
        );
        let pool = Pool::builder(manager)
            .max_size(2)
            .build()
            .expect("the fixture pool builds");
        pool.get()
            .await
            .expect("a fixture connection")
            .batch_execute(seed)
            .await
            .expect("the seed commits");
        Self {
            postgres,
            store: PostgresStore { pool: Some(pool) },
            availability: Availability::default(),
        }
    }

    async fn close(self) {
        if let Some(pool) = self.store.pool.as_ref() {
            pool.close();
        }
        self.postgres
            .close_async()
            .await
            .expect("the fixture database stops");
    }
}

struct RecordingUsers<'store> {
    inner: PostgresTeamInfoStore<'store>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl RecordingUsers<'_> {
    fn recorded(&self) -> Vec<Vec<String>> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl TeamInfoStore for RecordingUsers<'_> {
    async fn team(&self, team_id: &str) -> Result<Option<JsonData>, TeamInfoStoreError> {
        self.inner.team(team_id).await
    }

    async fn keys(
        &self,
        team_id: &str,
        limit: Option<i64>,
    ) -> Result<Vec<LiteLLMVerificationToken>, TeamInfoStoreError> {
        self.inner.keys(team_id, limit).await
    }

    async fn memberships(
        &self,
        team_id: &str,
    ) -> Result<Vec<LiteLLMTeamMembership>, TeamInfoStoreError> {
        self.inner.memberships(team_id).await
    }

    async fn budget(
        &self,
        budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTableFull>, TeamInfoStoreError> {
        self.inner.budget(budget_id).await
    }

    async fn users(&self, user_ids: &[String]) -> Result<Vec<UserRow>, TeamInfoStoreError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(user_ids.to_vec());
        self.inner.users(user_ids).await
    }

    async fn access_groups(
        &self,
        ids: &[String],
    ) -> Result<BTreeMap<String, AccessGroupTable>, TeamInfoStoreError> {
        self.inner.access_groups(ids).await
    }
}

#[tokio::test]
async fn member_hydration_fills_email_and_alias() {
    let fixture = Fixture::start(HYDRATION_SEED).await;
    let recording = RecordingUsers {
        inner: PostgresTeamInfoStore {
            store: &fixture.store,
            availability: &fixture.availability,
        },
        calls: Mutex::new(Vec::new()),
    };
    let caller = auth(super::ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let response = run_store(
        Some(&recording),
        Some("t1"),
        None,
        call,
        None::<&NoSpendCache>,
    )
    .await
    .expect("the seeded team reads");
    assert_eq!(
        member_triples(&response.team_info),
        [
            (Some("u2"), Some("two@example.com"), Some("Two")),
            (Some("u1"), Some("one@example.com"), Some("One")),
            (Some("u2"), Some("two@example.com"), Some("Two")),
        ]
    );
    drop(recording);
    fixture.close().await;
}

#[tokio::test]
async fn member_hydration_reads_every_id_once() {
    let fixture = Fixture::start(HYDRATION_SEED).await;
    let recording = RecordingUsers {
        inner: PostgresTeamInfoStore {
            store: &fixture.store,
            availability: &fixture.availability,
        },
        calls: Mutex::new(Vec::new()),
    };
    let caller = auth(super::ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let response = run_store(
        Some(&recording),
        Some("t1"),
        None,
        call,
        None::<&NoSpendCache>,
    )
    .await
    .expect("the seeded team reads");
    assert_eq!(response.team_info.base.members_with_roles.len(), 3);
    assert!(response.team_info.base.admins.is_empty());
    assert!(response.team_info.base.members.is_empty());
    assert!(response.team_info.base.models.is_empty());
    assert_eq!(
        recording.recorded(),
        [vec![String::from("u1"), String::from("u2")]]
    );
    drop(recording);
    fixture.close().await;
}

#[tokio::test]
async fn default_budget_missing_row_keeps_the_team() {
    let fixture = Fixture::start(BUDGET_SEED).await;
    let store = PostgresTeamInfoStore {
        store: &fixture.store,
        availability: &fixture.availability,
    };
    let caller = auth(super::ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let response = run_store(Some(&store), Some("t1"), None, call, None::<&NoSpendCache>)
        .await
        .expect("a team whose default budget row is gone still reads");
    assert!(response.team_info.extra.team_member_budget_table.is_none());
    assert_eq!(response.team_memberships.len(), 1);
    assert_eq!(response.team_memberships[0].user_id, "u1");
    assert_eq!(
        response.team_memberships[0].budget_source,
        MemberBudgetSource::NoBudget
    );
    fixture.close().await;
}

#[tokio::test]
async fn default_budget_found_row_is_attached() {
    let fixture = Fixture::start(BUDGET_SEED).await;
    let store = PostgresTeamInfoStore {
        store: &fixture.store,
        availability: &fixture.availability,
    };
    let caller = auth(super::ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let response = run_store(Some(&store), Some("t2"), None, call, None::<&NoSpendCache>)
        .await
        .expect("a team whose default budget row exists reads");
    let table = response
        .team_info
        .extra
        .team_member_budget_table
        .as_ref()
        .expect("the budget row is attached");
    assert_eq!(table.budget.budget_id.as_deref(), Some("b2"));
    assert_eq!(
        response.team_memberships[0].budget_source,
        MemberBudgetSource::TeamDefault
    );
    fixture.close().await;
}

#[tokio::test]
async fn team_keys_keep_the_stored_rows_and_the_limit() {
    let fixture = Fixture::start(KEY_TEAM_SEED).await;
    let store = PostgresTeamInfoStore {
        store: &fixture.store,
        availability: &fixture.availability,
    };
    let limited = store
        .keys("t1", Some(1))
        .await
        .expect("the seeded keys read");
    assert_eq!(limited.len(), 1);
    let all = store.keys("t1", None).await.expect("the seeded keys read");
    let mut tokens: Vec<&str> = all
        .iter()
        .map(|key| {
            key.token
                .as_ref()
                .expect("every seeded key stores a token")
                .expose_secret()
        })
        .collect();
    tokens.sort_unstable();
    assert_eq!(tokens, ["tok-aa", "tok-expired", "tok-zz"]);
    assert!(all.iter().all(|key| key.team_id.as_deref() == Some("t1")));
    fixture.close().await;
}

#[tokio::test]
async fn encoded_json_columns_decode_after_team_writes() {
    let fixture = Fixture::start(ENCODED_JSON_SEED).await;
    let store = PostgresTeamInfoStore {
        store: &fixture.store,
        availability: &fixture.availability,
    };
    let caller = auth(super::ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let response = run_store(Some(&store), Some("t1"), None, call, None::<&NoSpendCache>)
        .await
        .expect("a team row written with JSON text reads");
    let info = &response.team_info;
    assert_eq!(
        info.base
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("cost_center")),
        Some(&JsonData::String(String::from("Ops")))
    );
    let spend = info.extra.model_spend.0.as_ref();
    assert!(spend.is_some_and(|models| models.contains_key("gpt-4")));
    let budgets = info.extra.model_max_budget.0.as_ref();
    assert!(budgets.is_some_and(|models| models.contains_key("gpt-4")));
    assert_eq!(info.base.members_with_roles.len(), 1);
    assert_eq!(
        info.base.members_with_roles[0].user_id.as_deref(),
        Some("u1")
    );
    fixture.close().await;
}

#[tokio::test]
async fn model_aliases_text_reads_as_the_map() {
    let fixture = Fixture::start(MODEL_ALIAS_SEED).await;
    let store = PostgresTeamInfoStore {
        store: &fixture.store,
        availability: &fixture.availability,
    };
    let caller = auth(super::ADMIN);
    let roles = OrgRolesFake::new(&[]);
    let team_access = access(&roles);
    let general_settings = settings(None);
    let call = Call {
        auth: &caller,
        access: &team_access,
        settings: &general_settings,
    };
    let response = run_store(Some(&store), Some("t1"), None, call, None::<&NoSpendCache>)
        .await
        .expect("a team whose aliases were stored as text reads");
    let table = response
        .team_info
        .extra
        .litellm_model_table
        .as_ref()
        .expect("the model table is attached");
    assert_eq!(
        table.model_aliases,
        Some(ModelAliases::Map(BTreeMap::from([(
            String::from("fast"),
            JsonData::String(String::from("gpt-4o")),
        )])))
    );
    fixture.close().await;
}

#[tokio::test]
async fn access_groups_resolve_only_the_requested_ids() {
    let fixture = Fixture::start(ACCESS_GROUP_SEED).await;
    let store = PostgresTeamInfoStore {
        store: &fixture.store,
        availability: &fixture.availability,
    };
    let requested = [
        String::from("ag-two"),
        String::from("ghost"),
        String::from("ag-two"),
    ];
    let groups = store
        .access_groups(&requested)
        .await
        .expect("the seeded access groups read");
    assert_eq!(groups.len(), 1);
    let group = groups
        .get("ag-two")
        .expect("the requested access group resolves");
    assert_eq!(group.access_group_name, "Group Two");
    assert_eq!(group.access_model_names, ["gpt-4"]);
    assert_eq!(group.access_mcp_server_ids, ["mcp-1"]);
    assert_eq!(group.access_agent_ids, ["agent-1"]);
    fixture.close().await;
}
