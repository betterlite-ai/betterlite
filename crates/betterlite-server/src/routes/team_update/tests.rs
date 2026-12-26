#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "each test states one routed database effect end to end"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Extension;
use axum::body::{Bytes, to_bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use betterlite_auth::auth_context_sources::router_settings::MAX_ROUTER_SETTINGS_BYTES;
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_base::auth_context::AuthContext;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use super::state::TeamUpdateRouteState;
use super::update_team_handler;
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::tests::router_from_config;
use crate::router_views::RouterViews;
use crate::routes::tests::{snapshot_over, state_for};
use crate::state::ServerState;
use crate::state::audit_sink::Slot as AuditSinkSlot;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

#[test]
fn update_team_route_audits_through_the_shared_pipeline() {
    let state = state_for(&shared_config());
    let route = TeamUpdateRouteState::build(&state);
    let audit = route
        .audit
        .as_ref()
        .expect("a writer store makes the route audit");
    let parts = AuditSinkSlot::parts(&state);
    assert!(Arc::ptr_eq(audit, &parts.sink));
    assert!(Arc::ptr_eq(&route.audit_spawner, &parts.spawner));
}

#[test]
fn team_update_follows_a_swapped_cost_map() {
    let state = state_for(&shared_config());
    let route = TeamUpdateRouteState::build(&state);
    assert!(Arc::ptr_eq(&route.model_cost, &state.shared.model_cost));
    let only_new = "a-model-only-the-new-map-lists";
    assert!(
        !route
            .model_cost
            .load()
            .catalog
            .entries
            .contains_key(only_new)
    );
    state.shared.model_cost.store(snapshot_over(
        r#"{"a-model-only-the-new-map-lists": {"litellm_provider": "anthropic"}}"#,
    ));
    assert!(
        route
            .model_cost
            .load()
            .catalog
            .entries
            .contains_key(only_new)
    );
}

const PROXY_ADMIN: &str = r#"{"user_id":"admin","user_role":"proxy_admin"}"#;

const MOVE: &[u8] = br#"{"team_id":"team-a","organization_id":"org-1"}"#;

const MOVE_NULL_TEAM: &[u8] = br#"{"team_id":"team-null","organization_id":"org-1"}"#;

#[tokio::test]
async fn update_route_evicts_through_the_slot_invalidation() {
    let state = state_for(&shared_config());
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let shared = Slot::composed(&state.auth_key_lookup)
        .map(|composed| Arc::clone(&composed.invalidation))
        .expect("the installed slot hands out its writer");
    let route = TeamUpdateRouteState::build(&state);
    let invalidation = route
        .invalidation
        .as_ref()
        .expect("the route holds the shared writer");
    assert!(Arc::ptr_eq(invalidation, &shared));
}

fn seed(org_models: &str) -> String {
    format!(
        r#"
INSERT INTO "LiteLLM_BudgetTable" (budget_id, max_budget, created_by, updated_by)
VALUES ('budget-org-1', 100, 'seed', 'seed');
INSERT INTO "LiteLLM_OrganizationTable" (organization_id, organization_alias, budget_id, models, created_by, updated_by)
VALUES ('org-1', 'Org One', 'budget-org-1', {org_models}, 'seed', 'seed');
INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias, admins, members, members_with_roles, models, organization_id)
VALUES ('team-a', 'Alpha', ARRAY[]::text[], ARRAY[]::text[], '[{{"user_id":"member-one","role":"user"}}]'::jsonb, ARRAY['gpt-4o','router-alias','pre-alias']::text[], NULL);
"#
    )
}

// A proxy admin's move auto-adds the roster through B828, and the organization grant is read through the router facts.
#[tokio::test]
async fn organization_move_auto_adds_members_and_reads_the_router_facts() {
    let database = Database::provision().await;
    database.execute(&seed("ARRAY['openai/*']::text[]")).await;
    let config = config_with_router(database.url());
    let state = state_for(&config);
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    install_router(&state, &config);
    let response = Box::pin(update_team_handler(
        State(Arc::new(TeamUpdateRouteState::build(&state))),
        Some(Extension(caller_context(PROXY_ADMIN))),
        HeaderMap::new(),
        Bytes::from_static(MOVE),
    ))
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(membership_count(&database, "member-one").await, 1);
    assert_eq!(
        database.organization_of("team-a").await.as_deref(),
        Some("org-1")
    );
    database.close().await;
}

// A model access group declared on a deployment admits the team's models through the organization's models grant.
#[tokio::test]
async fn organization_move_reads_the_model_access_group_grant() {
    let database = Database::provision().await;
    database.execute(&seed("ARRAY['group-a']::text[]")).await;
    let config = config_with_router(database.url());
    let state = state_for(&config);
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    install_router(&state, &config);
    let response = Box::pin(update_team_handler(
        State(Arc::new(TeamUpdateRouteState::build(&state))),
        Some(Extension(caller_context(PROXY_ADMIN))),
        HeaderMap::new(),
        Bytes::from_static(MOVE),
    ))
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        database.organization_of("team-a").await.as_deref(),
        Some("org-1")
    );
    database.close().await;
}

// Prisma's generated client reads a NULL required array column as [], so the move reaches the model check instead of failing the row decode.
#[tokio::test]
async fn null_list_columns_read_as_empty_lists() {
    let database = Database::provision().await;
    database.execute(&seed("ARRAY['openai/*']::text[]")).await;
    database
        .execute(
            r#"INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias) VALUES ('team-null', 'Null');"#,
        )
        .await;
    let state = state_for(&config_without_router(database.url()));
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let response = Box::pin(update_team_handler(
        State(Arc::new(TeamUpdateRouteState::build(&state))),
        Some(Extension(caller_context(PROXY_ADMIN))),
        HeaderMap::new(),
        Bytes::from_static(MOVE_NULL_TEAM),
    ))
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        &*body,
        br#"{"error":{"message":"No models configured on proxy","type":"internal_server_error","param":null,"code":"500"}}"#
    );
    database.close().await;
}

// A proxy without deployments has no llm_router, so the move answers 500 before the team changes.
#[tokio::test]
async fn organization_move_without_deployments_answers_no_llm_router() {
    let database = Database::provision().await;
    database.execute(&seed("ARRAY['openai/*']::text[]")).await;
    let state = state_for(&config_without_router(database.url()));
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let response = Box::pin(update_team_handler(
        State(Arc::new(TeamUpdateRouteState::build(&state))),
        Some(Extension(caller_context(PROXY_ADMIN))),
        HeaderMap::new(),
        Bytes::from_static(MOVE),
    ))
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        &*body,
        br#"{"error":{"message":"No models configured on proxy","type":"internal_server_error","param":null,"code":"500"}}"#
    );
    assert_eq!(database.organization_of("team-a").await, None);
    database.close().await;
}

// A team update accepts weights naming its own config-only deployment under the public name and answers 400 for another team and an oversized payload.
#[tokio::test]
async fn team_router_weights_accept_own_config_deployment_and_reject_foreign_or_oversized() {
    let database = Database::provision().await;
    database.execute(&seed("ARRAY['openai/*']::text[]")).await;
    database
        .execute(
            r#"INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias) VALUES ('team-b', 'Beta');"#,
        )
        .await;
    let text = format!(
        "model_list:\n  - model_name: public\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: k\n    model_info:\n      id: dep-team-a\n      team_id: team-a\n      team_public_model_name: public\ngeneral_settings:\n  database_url: \"{}\"\n",
        database.url()
    );
    let state = state_for(
        &ConfigLoader {
            lookup: BTreeMap::<String, String>::new(),
        }
        .load(&text)
        .unwrap(),
    );
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let own = br#"{"team_id":"team-a","router_settings":{"weights":{"public":{"dep-team-a":1}}}}"#;
    let response = Box::pin(update_team_handler(
        State(Arc::new(TeamUpdateRouteState::build(&state))),
        Some(Extension(caller_context(PROXY_ADMIN))),
        HeaderMap::new(),
        Bytes::from_static(own),
    ))
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let stored: Option<String> = {
        let client = database.store.session().await.expect("a database session");
        let row = client
            .query_one(
                r#"SELECT "router_settings"::text FROM "LiteLLM_TeamTable" WHERE "team_id" = 'team-a'"#,
                &[],
            )
            .await
            .expect("the updated team row");
        row.get(0)
    };
    assert!(stored.unwrap_or_default().contains("dep-team-a"));
    let foreign =
        br#"{"team_id":"team-b","router_settings":{"weights":{"public":{"dep-team-a":1}}}}"#;
    let foreign_response = Box::pin(update_team_handler(
        State(Arc::new(TeamUpdateRouteState::build(&state))),
        Some(Extension(caller_context(PROXY_ADMIN))),
        HeaderMap::new(),
        Bytes::from_static(foreign),
    ))
    .await;
    assert_eq!(foreign_response.status(), StatusCode::BAD_REQUEST);
    let oversized = format!(
        r#"{{"team_id":"team-a","router_settings":{{"weights":{{"public":{{"dep-team-a":1}}}},"pad":"{}"}}}}"#,
        "x".repeat(MAX_ROUTER_SETTINGS_BYTES)
    );
    let oversized_response = Box::pin(update_team_handler(
        State(Arc::new(TeamUpdateRouteState::build(&state))),
        Some(Extension(caller_context(PROXY_ADMIN))),
        HeaderMap::new(),
        Bytes::from(oversized.into_bytes()),
    ))
    .await;
    assert_eq!(oversized_response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(oversized_response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(
        String::from_utf8(body.to_vec())
            .unwrap()
            .contains("router settings exceed one MiB")
    );
    database.close().await;
}

// the installed router cell the org move's model check reads, built from the same config the server state was
fn install_router(state: &Arc<ServerState>, config: &Config) {
    let views = RouterViews {
        handle: Arc::new(RouterHandle::new(Some(router_from_config(config, false)))),
    };
    *state
        .virtual_key_auth
        .central_ports
        .router
        .lock()
        .expect("the router cell locks") = Some(Arc::new(views));
}

fn config_with_router(url: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: k\n    model_info:\n      access_groups:\n        - group-a\nrouter_settings:\n  model_group_alias:\n    router-alias: gpt-4o\nlitellm_settings:\n  model_alias_map:\n    pre-alias: gpt-4o\ngeneral_settings:\n  database_url: \"{url}\"\n"
    ))
    .unwrap()
}

fn config_without_router(url: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!("general_settings:\n  database_url: \"{url}\"\n"))
    .unwrap()
}

async fn membership_count(database: &Database, user_id: &str) -> i64 {
    let sql = format!(
        r#"SELECT count(*) FROM "LiteLLM_OrganizationMembership" WHERE "organization_id" = 'org-1' AND "user_id" = '{user_id}'"#
    );
    database.scalar_i64(&sql).await
}

fn auth_source(fields: &str) -> UserAPIKeyAuth {
    let map: BTreeMap<String, JsonData> = serde_json::from_str(fields).expect("auth fields");
    UserAPIKeyAuth::construct(AuthInput::Dict(map)).expect("auth constructs")
}

fn caller_context(fields: &str) -> AuthContext {
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"user","auth_method":"api_key"}"#,
    )
    .expect("test principal");
    principal.source_key = SourceKey(Some(auth_source(fields)));
    AuthContext { principal }
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Database {
    store: PostgresStore,
    fixture: PostgresFixture,
}

impl Database {
    async fn provision() -> Self {
        let url = Environment::parse_from(["team-update-routes-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the migration text");
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("the postgres fixture");
        let manager = Manager::new(
            fixture
                .options
                .url
                .expose_secret()
                .parse()
                .expect("the postgres url"),
            NoTls,
        );
        let pool = Pool::builder(manager)
            .max_size(4)
            .build()
            .expect("the postgres pool");
        Self {
            store: PostgresStore { pool: Some(pool) },
            fixture,
        }
    }

    fn url(&self) -> &str {
        self.fixture.options.url.expose_secret()
    }

    async fn execute(&self, sql: &str) {
        let client = self.store.session().await.expect("a database session");
        client.batch_execute(sql).await.expect("the seed statement");
    }

    async fn scalar_i64(&self, sql: &str) -> i64 {
        let client = self.store.session().await.expect("a database session");
        let row = client.query_one(sql, &[]).await.expect("the scalar query");
        row.get(0)
    }

    async fn organization_of(&self, team_id: &str) -> Option<String> {
        let sql = format!(
            r#"SELECT "organization_id" FROM "LiteLLM_TeamTable" WHERE "team_id" = '{team_id}'"#
        );
        let client = self.store.session().await.expect("a database session");
        let row = client.query_one(&sql, &[]).await.expect("the team query");
        row.get(0)
    }

    async fn close(self) {
        if let Some(pool) = self.store.pool.as_ref() {
            pool.close();
        }
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}
