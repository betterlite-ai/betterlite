#![cfg(test)]
#![allow(
    clippy::disallowed_types,
    clippy::too_many_lines,
    reason = "the object rows tests hold the empty store slot startup fills later and assert whole row shapes"
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};

use betterlite_auth::agent_policy::{AgentExecutionMode, IdentityProvider};
use betterlite_auth::budget_snapshots::lax_datetime::LaxDateTime;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_db::tool_records::records::{ToolInputPolicy, ToolOutputPolicy};
use betterlite_guardrails::guardrail_registry::build::GuardrailFactories;
use betterlite_guardrails::guardrail_registry::handler::{
    HandlerSettings, InMemoryGuardrailHandler,
};
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_guardrails::guardrail_registry::registry::GuardrailRegistry;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_guardrails::tool_policy::{RequestToolNames, ToolPolicyLookup};
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::PolicyRegistry;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_prompts::registry::prompt_endpoint_contracts::rows::PromptRowJson;
use betterlite_redis::config_sync::publish::{PublishChange, redis_config_change_publisher};
use chrono::{DateTime, Utc};
use clap::Parser;
use deadpool_postgres::{GenericClient as _, Manager, Pool};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::NoTls;

use crate::deployment_sync::ports::DatabaseHandle;

use super::DatabaseObjectRows;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Case {
    fixture: PostgresFixture,
    store: PostgresStore,
}

impl Case {
    async fn start() -> Self {
        let url = Environment::parse_from(["object-rows-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).unwrap();
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .unwrap();
        let config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(2)
            .build()
            .unwrap();
        Self {
            fixture,
            store: PostgresStore { pool: Some(pool) },
        }
    }

    async fn seed(&self, sql: &str) {
        let client = self.store.session().await.unwrap();
        client.batch_execute(sql).await.unwrap();
    }

    async fn close(self) {
        self.store.pool.unwrap().close();
        yield_now().await;
        self.fixture.close_async().await.unwrap();
    }
}

struct Harness {
    rows: DatabaseObjectRows,
    guardrails: Arc<GuardrailRuntime<DatabaseGuardrailRows>>,
    policies: Arc<Mutex<PolicyRegistry>>,
    attachments: Arc<Mutex<AttachmentRegistry>>,
    tool_policies: Arc<Mutex<ToolPolicyRegistry>>,
}

struct NoPolicies;

impl ToolPolicyLookup for NoPolicies {
    fn is_initialized(&self) -> bool {
        false
    }

    fn effective_policies(
        &self,
        _tool_names: &[String],
        _key_permission_id: Option<&str>,
        _team_permission_id: Option<&str>,
    ) -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    fn output_policy(&self, _tool_name: &str) -> String {
        String::new()
    }
}

struct NoNames;

impl RequestToolNames for NoNames {
    fn names(&self, _route: &str, _request_data: &BTreeMap<String, GuardrailValue>) -> Vec<String> {
        Vec::new()
    }
}

fn handler() -> InMemoryGuardrailHandler {
    let factories = GuardrailFactories::new(Arc::new(NoPolicies), Arc::new(NoNames));
    InMemoryGuardrailHandler::new(
        factories,
        Box::new(BTreeMap::<String, String>::new()),
        HandlerSettings {
            strict_modes: true,
            global_skip_tool_message: false,
        },
    )
}

fn build_harness(store: Arc<PostgresStore>) -> Harness {
    let slot = Arc::new(OnceLock::new());
    assert!(slot.set(Arc::clone(&store)).err().is_none());
    let availability = Arc::new(Availability::default());
    let publish: PublishChange<TableError> = redis_config_change_publisher(None);
    let adapter = DatabaseGuardrailRows::new(Arc::clone(&slot), Arc::clone(&availability), publish);
    let guardrails = Arc::new(GuardrailRuntime::new(
        handler(),
        GuardrailRegistry::new(adapter),
    ));
    let policies = Arc::new(Mutex::new(PolicyRegistry::default()));
    let attachments = Arc::new(Mutex::new(AttachmentRegistry::default()));
    let tool_policies = Arc::new(Mutex::new(ToolPolicyRegistry::default()));
    let rows = DatabaseObjectRows::new(
        DatabaseHandle {
            store,
            availability,
        },
        Arc::clone(&guardrails),
        Arc::clone(&policies),
        Arc::clone(&attachments),
        Arc::clone(&tool_policies),
    );
    Harness {
        rows,
        guardrails,
        policies,
        attachments,
        tool_policies,
    }
}

fn words(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| String::from(*value)).collect()
}

fn instant(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

fn decimal(text: &str) -> Decimal {
    text.parse().unwrap()
}

const GUARDRAIL_ROW_ONE: &str = r#"INSERT INTO "LiteLLM_GuardrailsTable"
    (guardrail_id, guardrail_name, litellm_params, guardrail_info, created_at, updated_at)
    VALUES ('g-1', 'pii-guard',
        to_jsonb('{"guardrail":"bedrock","mode":"pre_call"}'::text),
        to_jsonb('{}'::text),
        '2026-01-02 03:04:05', '2026-01-02 03:04:05')"#;

const GUARDRAIL_ROW_TWO: &str = r#"INSERT INTO "LiteLLM_GuardrailsTable"
    (guardrail_id, guardrail_name, litellm_params, guardrail_info, created_at, updated_at)
    VALUES ('g-2', 'toxicity-guard',
        to_jsonb('{"guardrail":"bedrock","mode":"pre_call"}'::text),
        to_jsonb('{}'::text),
        '2026-01-03 03:04:05', '2026-01-03 03:04:05')"#;

const POLICY_SEED: &str = r#"INSERT INTO "LiteLLM_PolicyTable"
    ("policy_id", "policy_name", "version_number", "version_status", "is_latest",
     "inherit", "description", "guardrails_add", "guardrails_remove", "condition",
     "pipeline", "created_at", "updated_at", "created_by", "updated_by",
     "published_at", "production_at")
    VALUES
    ('p-1', 'pii', 1, 'production', true, 'base', 'masks pii',
     ARRAY['presidio'], ARRAY['legacy'], '{"model": "gpt-4"}'::jsonb, NULL,
     '2026-01-01 00:00:00', '2026-01-01 00:00:00', 'admin', 'admin',
     '2026-01-01 00:00:00', '2026-01-01 00:00:00'),
    ('p-2', 'draft', 2, 'draft', false, NULL, NULL,
     ARRAY[]::TEXT[], ARRAY[]::TEXT[], '{}'::jsonb, NULL,
     '2026-01-03 00:00:00', '2026-01-03 00:00:00', NULL, NULL, NULL, NULL)"#;

const ATTACHMENT_SEED: &str = r#"INSERT INTO "LiteLLM_PolicyAttachmentTable"
    ("attachment_id", "policy_name", "scope", "teams", "keys", "models", "tags",
     "priority", "is_default", "created_at", "updated_at", "created_by", "updated_by")
    VALUES
    ('a-1', 'pii', 'team', ARRAY['team-a'], ARRAY[]::TEXT[], ARRAY['gpt-4'],
     ARRAY['prod'], 5, true, '2026-01-02 00:00:00', '2026-01-02 00:00:00', 'admin', NULL),
    ('a-2', 'pii', '*', ARRAY[]::TEXT[], ARRAY[]::TEXT[], ARRAY[]::TEXT[],
     ARRAY[]::TEXT[], NULL, false, '2026-01-01 00:00:00', '2026-01-01 00:00:00', NULL, NULL)"#;

const AGENT_SEED: &str = r#"INSERT INTO "LiteLLM_ObjectPermissionTable"
    (object_permission_id, mcp_servers, mcp_access_groups, mcp_toolsets,
     mcp_tool_permissions, models, agents)
    VALUES
    ('perm-1', ARRAY['server-a'], ARRAY['group-a'], ARRAY['toolset-a'],
     '{"server-a": ["tool-a", "tool-b"]}'::jsonb, ARRAY['gpt-4o'],
     ARRAY['child-agent']);
    INSERT INTO "LiteLLM_AgentsTable"
    (agent_id, agent_name, litellm_params, agent_card_params, static_headers,
     extra_headers, kill_switch, access_group_ids, object_permission_id, spend,
     identity_managed, enabled, execution_mode, tpm_limit, rpm_limit,
     session_tpm_limit, session_rpm_limit, created_at, created_by, updated_at,
     updated_by)
    VALUES
    ('agent-1', 'support', '{"model": "gpt-4o"}'::jsonb, '{"name": "support"}'::jsonb,
     '{"x-team": "support"}'::jsonb, ARRAY['x-extra: one'],
     '{"url": "https://agent.example/stop", "auth": {"type": "bearer", "token": "tok-secret"}}'::jsonb,
     ARRAY['group-a'], 'perm-1', 0.1, true, false, 'delegated', 2000000000, NULL, 10, 20,
     '2026-02-01 10:00:00.123', 'creator', '2026-02-02 11:30:00.456', 'editor');
    INSERT INTO "LiteLLM_AgentIdentity"
    (agent_id, active, provider, issuer, tenant_id, client_id, service_principal_id,
     required_roles, required_scopes, revision, last_authenticated_at)
    VALUES
    ('agent-1', true, 'microsoft_entra', 'https://login.example/v2.0',
     '550e8400-e29b-41d4-a716-446655440000',
     '550e8400-e29b-41d4-a716-446655440001',
     '550e8400-e29b-41d4-a716-446655440002', ARRAY['agent.admin'],
     ARRAY['user_impersonation'], 'rev-1', '2026-01-15 08:00:00');
    INSERT INTO "LiteLLM_AgentsTable"
    (agent_id, agent_name, agent_card_params, created_at, created_by, updated_at, updated_by)
    VALUES
    ('agent-old', 'older', '{}'::jsonb, '2026-01-01 00:00:00', 'creator',
     '2026-01-01 00:00:00', 'creator')"#;

const AGENT_BAD_SEED: &str = r#"INSERT INTO "LiteLLM_AgentsTable"
    (agent_id, agent_name, agent_card_params, created_by, updated_by)
    VALUES ('agent-bad', 'broken', '{}'::jsonb, 'creator', 'creator');
    INSERT INTO "LiteLLM_AgentIdentity"
    (agent_id, provider, issuer, tenant_id, client_id, revision)
    VALUES ('agent-bad', 'microsoft_entra', 'https://login.example/v2.0/bad',
        'sentinel-tenant', '550e8400-e29b-41d4-a716-446655440003', 'rev-bad')"#;

const PROMPT_SEED: &str = r#"INSERT INTO "LiteLLM_PromptTable"
    ("id", "prompt_id", "version", "environment", "created_by",
     "created_at", "updated_at", "litellm_params", "prompt_info")
    VALUES
    ('prompt-row-1', 'greeting', 2, 'staging', 'creator',
     '2026-01-02 03:04:05.1', '2026-01-03 04:05:06.123',
     '{"prompt_integration":"object"}'::jsonb,
     to_jsonb('{"prompt_type":"db"}'::text)),
    ('prompt-row-2', 'farewell', 1, 'development', NULL,
     '2026-01-04 00:00:00', '2026-01-04 00:00:00.000',
     to_jsonb('{"prompt_integration":"text"}'::text), NULL)"#;

const PROMPT_BAD_SEED: &str = r#"INSERT INTO "LiteLLM_PromptTable"
    ("id", "prompt_id", "version", "environment", "litellm_params",
     "created_at", "updated_at")
    VALUES
    ('prompt-row-3', 'malformed', 1, 'development', '[1, 2]'::jsonb,
     '2026-01-05 00:00:00', '2026-01-05 00:00:00')"#;

const SEARCH_TOOLS_SEED: &str = r#"INSERT INTO "LiteLLM_SearchToolsTable"
    ("search_tool_id", "search_tool_name", "litellm_params", "search_tool_info",
     "created_at", "updated_at")
    VALUES
    ('tool-new', 'web-search',
     '{"search_provider":"tavily","api_key":"sk-secret","api_base":"https://search.example","timeout":2.5,"max_retries":3}'::jsonb,
     '{"source":"seed"}'::jsonb,
     '2026-01-02 00:00:00.123', '2026-01-03 00:00:00'),
    ('tool-old', 'old-search',
     '{"search_provider":"duckduckgo"}'::jsonb,
     NULL,
     '2026-01-01 00:00:00', '2026-01-01 00:00:00')"#;

const TOOL_POLICY_SEED: &str = r#"INSERT INTO "LiteLLM_ToolTable"
    ("tool_id", "tool_name", "input_policy", "output_policy")
    VALUES
    ('tool-1', 'search', 'trusted', 'trusted'),
    ('tool-2', 'write', 'blocked', 'untrusted');
    INSERT INTO "LiteLLM_ObjectPermissionTable"
    ("object_permission_id", "blocked_tools")
    VALUES
    ('perm-1', ARRAY['write', 'delete']),
    ('perm-2', ARRAY[]::TEXT[])"#;

#[tokio::test]
async fn guardrail_poll_adds_a_row_seeded_after_the_first_poll() {
    let case = Case::start().await;
    case.seed(GUARDRAIL_ROW_ONE).await;
    let harness = build_harness(Arc::new(case.store.clone()));
    harness.rows.sync_guardrails_from_db().await;
    {
        let first_handler = harness.guardrails.handler().read().await;
        assert_eq!(first_handler.list_in_memory_guardrails().len(), 1);
        let first_row = first_handler
            .get_guardrail_by_id("g-1")
            .expect("the first poll stores g-1");
        assert_eq!(first_row.guardrail_name, "pii-guard");
        assert_eq!(
            first_handler.get_source("g-1"),
            Some(GuardrailDefinitionLocation::Db)
        );
        drop(first_handler);
    };
    case.seed(GUARDRAIL_ROW_TWO).await;
    harness.rows.sync_guardrails_from_db().await;
    {
        let second_handler = harness.guardrails.handler().read().await;
        let mut sorted_ids: Vec<String> = second_handler
            .list_in_memory_guardrails()
            .into_iter()
            .filter_map(|guardrail| guardrail.guardrail_id)
            .collect();
        sorted_ids.sort();
        assert_eq!(sorted_ids, words(&["g-1", "g-2"]));
        assert_eq!(
            second_handler.get_source("g-1"),
            Some(GuardrailDefinitionLocation::Db)
        );
        assert_eq!(
            second_handler.get_source("g-2"),
            Some(GuardrailDefinitionLocation::Db)
        );
        assert_eq!(
            second_handler
                .get_guardrail_by_id("g-2")
                .map(|guardrail| guardrail.guardrail_name.as_str()),
            Some("toxicity-guard")
        );
        drop(second_handler);
    };
    case.close().await;
}

#[tokio::test]
async fn policy_and_attachment_sync_load_seeded_rows() {
    let case = Case::start().await;
    case.seed(POLICY_SEED).await;
    case.seed(ATTACHMENT_SEED).await;
    let harness = build_harness(Arc::new(case.store.clone()));
    harness.rows.sync_policies_from_db().await.unwrap();
    harness.rows.sync_attachments_from_db().await.unwrap();
    {
        let policy_guard = harness.policies.lock().unwrap();
        assert!(policy_guard.initialized);
        assert_eq!(policy_guard.policies.len(), 1);
        let entry = policy_guard.policies.get("pii").expect("the pii policy");
        assert_eq!(entry.inherit.as_deref(), Some("base"));
        assert_eq!(entry.description.as_deref(), Some("masks pii"));
        assert_eq!(entry.guardrails.add, Some(words(&["presidio"])));
        assert_eq!(entry.guardrails.remove, Some(words(&["legacy"])));
        let model = entry
            .condition
            .as_ref()
            .and_then(|condition| condition.model.as_ref())
            .expect("the model condition");
        assert_eq!(model.patterns().to_vec(), words(&["gpt-4"]));
        assert!(policy_guard.policies_by_id.contains_key("p-2"));
        drop(policy_guard);
    };
    {
        let attachment_guard = harness.attachments.lock().unwrap();
        assert!(attachment_guard.initialized);
        assert_eq!(attachment_guard.attachments.len(), 2);
        let first = attachment_guard.attachments.first().unwrap();
        assert_eq!(first.policy, "pii");
        assert_eq!(first.scope.as_deref(), Some("team"));
        assert_eq!(first.teams, Some(words(&["team-a"])));
        assert_eq!(first.keys, None);
        assert_eq!(first.models, Some(words(&["gpt-4"])));
        assert_eq!(first.tags, Some(words(&["prod"])));
        assert_eq!(first.priority, Some(5_i32));
        assert!(first.default);
        let second = attachment_guard
            .attachments
            .get(1)
            .expect("second attachment");
        assert_eq!(second.policy, "pii");
        assert_eq!(second.scope.as_deref(), Some("*"));
        assert_eq!(second.teams, None);
        assert_eq!(second.keys, None);
        assert_eq!(second.models, None);
        assert_eq!(second.tags, None);
        assert_eq!(second.priority, None);
        assert!(!second.default);
        drop(attachment_guard);
    };
    case.close().await;
}

#[tokio::test]
async fn agent_loader_converts_seeded_rows_and_surfaces_decode_failures() {
    let case = Case::start().await;
    case.seed(AGENT_SEED).await;
    let harness = build_harness(Arc::new(case.store.clone()));
    let loaded = harness.rows.get_all_agents_from_db().await.unwrap();
    assert_eq!(loaded.len(), 2);
    let ids: Vec<&str> = loaded
        .iter()
        .map(|listed| listed.agent_id.as_str())
        .collect();
    assert_eq!(ids, ["agent-1", "agent-old"]);
    let first_agent = loaded.first().unwrap();
    assert_eq!(first_agent.agent_name, "support");
    assert!(first_agent.identity_managed);
    assert!(!first_agent.enabled.0);
    assert_eq!(first_agent.execution_mode, AgentExecutionMode::Delegated);
    assert!(!first_agent.jwt_auth_configured);
    assert_eq!(first_agent.spend, Some(decimal("0.1")));
    assert_eq!(first_agent.tpm_limit, Some(2_000_000_000));
    assert_eq!(first_agent.rpm_limit, None);
    assert_eq!(first_agent.session_tpm_limit, Some(10));
    assert_eq!(first_agent.session_rpm_limit, Some(20));
    assert_eq!(
        first_agent.static_headers,
        Some(BTreeMap::from([(
            String::from("x-team"),
            String::from("support")
        )]))
    );
    assert_eq!(first_agent.extra_headers, Some(words(&["x-extra: one"])));
    assert_eq!(first_agent.access_group_ids, Some(words(&["group-a"])));
    assert!(first_agent.keys.is_none());
    assert!(first_agent.search_score.is_none());
    assert_eq!(first_agent.created_by.as_deref(), Some("creator"));
    assert_eq!(first_agent.updated_by.as_deref(), Some("editor"));
    assert_eq!(
        first_agent.created_at,
        Some(LaxDateTime::Offset(String::from(
            "2026-02-01T10:00:00.123000Z"
        )))
    );
    assert_eq!(
        first_agent.updated_at,
        Some(LaxDateTime::Offset(String::from(
            "2026-02-02T11:30:00.456000Z"
        )))
    );
    let identity = first_agent
        .identity
        .as_ref()
        .expect("the agent has an identity");
    assert_eq!(identity.agent_id, "agent-1");
    assert!(identity.active.0);
    assert_eq!(identity.provider, IdentityProvider::MicrosoftEntra);
    assert_eq!(identity.tenant_id, "550e8400-e29b-41d4-a716-446655440000");
    assert_eq!(identity.client_id, "550e8400-e29b-41d4-a716-446655440001");
    assert_eq!(
        identity.service_principal_id.as_deref(),
        Some("550e8400-e29b-41d4-a716-446655440002")
    );
    assert_eq!(identity.issuer, "https://login.example/v2.0");
    assert_eq!(identity.required_roles, words(&["agent.admin"]));
    assert_eq!(identity.required_scopes.0, words(&["user_impersonation"]));
    assert_eq!(identity.revision, "rev-1");
    assert_eq!(
        identity.last_authenticated_at,
        Some(LaxDateTime::Offset(String::from("2026-01-15T08:00:00Z")))
    );
    let switch = serde_json::to_string(
        first_agent
            .kill_switch
            .as_ref()
            .expect("the agent has a kill switch"),
    )
    .unwrap();
    assert!(switch.contains("\"url\":\"https://agent.example/stop\""));
    assert!(switch.contains("\"method\":\"POST\""));
    assert!(switch.contains("\"type\":\"bearer\""));
    assert!(switch.contains("\"token\":\"tok-secret\""));
    let params = first_agent.litellm_params.as_ref().expect("litellm params");
    assert_eq!(
        params
            .get("model")
            .map(|raw| serde_json::from_str::<String>(raw.get()).unwrap()),
        Some(String::from("gpt-4o"))
    );
    assert_eq!(
        first_agent
            .agent_card_params
            .get("name")
            .map(|raw| serde_json::from_str::<String>(raw.get()).unwrap()),
        Some(String::from("support"))
    );
    let permission = first_agent
        .object_permission
        .as_ref()
        .expect("the agent has object permissions");
    assert_eq!(permission.len(), 6);
    assert_eq!(
        serde_json::from_str::<Vec<String>>(permission["mcp_servers"].get()).unwrap(),
        words(&["server-a"])
    );
    assert_eq!(
        serde_json::from_str::<Vec<String>>(permission["mcp_access_groups"].get()).unwrap(),
        words(&["group-a"])
    );
    assert_eq!(
        serde_json::from_str::<Vec<String>>(permission["mcp_toolsets"].get()).unwrap(),
        words(&["toolset-a"])
    );
    assert_eq!(
        serde_json::from_str::<Vec<String>>(permission["models"].get()).unwrap(),
        words(&["gpt-4o"])
    );
    assert_eq!(
        serde_json::from_str::<Vec<String>>(permission["agents"].get()).unwrap(),
        words(&["child-agent"])
    );
    assert_eq!(
        serde_json::from_str::<BTreeMap<String, Vec<String>>>(
            permission["mcp_tool_permissions"].get()
        )
        .unwrap(),
        BTreeMap::from([(String::from("server-a"), words(&["tool-a", "tool-b"]))])
    );
    let older = loaded.get(1).expect("second agent");
    assert_eq!(older.agent_name, "older");
    assert!(older.identity.is_none());
    assert!(older.object_permission.is_none());
    assert!(older.litellm_params.is_none());
    assert!(older.kill_switch.is_none());
    assert_eq!(older.tpm_limit, None);
    assert_eq!(older.rpm_limit, None);
    assert_eq!(older.session_tpm_limit, None);
    assert_eq!(older.session_rpm_limit, None);
    assert_eq!(older.created_by.as_deref(), Some("creator"));
    assert_eq!(
        older.created_at,
        Some(LaxDateTime::Offset(String::from("2026-01-01T00:00:00Z")))
    );
    case.seed(AGENT_BAD_SEED).await;
    let error = harness.rows.get_all_agents_from_db().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Error getting agents from DB: the agent identity row is unreadable"
    );
    case.close().await;
}

#[tokio::test]
async fn prompt_loader_reads_json_shapes_and_rejects_malformed_rows() {
    let case = Case::start().await;
    case.seed(PROMPT_SEED).await;
    let harness = build_harness(Arc::new(case.store.clone()));
    let prompts = harness.rows.get_all_prompts_from_db().await.unwrap();
    assert_eq!(prompts.len(), 2);
    let first = prompts
        .iter()
        .find(|row| row.id.as_str() == "prompt-row-1")
        .expect("the object row");
    assert_eq!(first.prompt_id, "greeting");
    assert_eq!(first.version, 2);
    assert_eq!(first.environment, "staging");
    assert_eq!(first.created_by.as_deref(), Some("creator"));
    assert_eq!(first.created_at, instant("2026-01-02T03:04:05.100Z"));
    assert_eq!(first.updated_at, instant("2026-01-03T04:05:06.123Z"));
    assert_eq!(
        serde_json::to_string(&first.litellm_params).unwrap(),
        r#"{"prompt_integration":"object"}"#
    );
    assert_eq!(
        first.prompt_info,
        Some(PromptRowJson::Text(String::from(r#"{"prompt_type":"db"}"#)))
    );
    let second = prompts
        .iter()
        .find(|row| row.id.as_str() == "prompt-row-2")
        .expect("the text row");
    assert_eq!(second.prompt_id, "farewell");
    assert_eq!(second.version, 1);
    assert_eq!(second.environment, "development");
    assert_eq!(second.created_by.as_deref(), None);
    assert_eq!(second.created_at, instant("2026-01-04T00:00:00Z"));
    assert_eq!(second.updated_at, instant("2026-01-04T00:00:00Z"));
    assert_eq!(
        second.litellm_params,
        PromptRowJson::Text(String::from(r#"{"prompt_integration":"text"}"#))
    );
    assert_eq!(second.prompt_info, None);
    case.seed(PROMPT_BAD_SEED).await;
    let error = harness.rows.get_all_prompts_from_db().await.unwrap_err();
    assert_eq!(error.to_string(), "stored row is not valid JSON");
    case.close().await;
}

#[tokio::test]
async fn search_tools_loader_returns_rows_newest_first() {
    let case = Case::start().await;
    case.seed(SEARCH_TOOLS_SEED).await;
    let harness = build_harness(Arc::new(case.store.clone()));
    let tools = harness.rows.get_all_search_tools_from_db().await.unwrap();
    assert_eq!(tools.len(), 2);
    let newest = tools.first().unwrap();
    assert_eq!(newest.search_tool_id.as_deref(), Some("tool-new"));
    assert_eq!(newest.search_tool_name, "web-search");
    assert_eq!(newest.litellm_params.search_provider, "tavily");
    assert_eq!(
        newest.litellm_params.api_base.as_deref(),
        Some("https://search.example")
    );
    assert_eq!(
        serde_json::to_string(&newest.litellm_params.timeout).unwrap(),
        "2.5"
    );
    assert_eq!(newest.litellm_params.max_retries, Some(3));
    assert_eq!(
        serde_json::to_string(&newest.litellm_params.api_key).unwrap(),
        "\"sk-secret\""
    );
    assert_eq!(
        newest.created_at.as_deref(),
        Some("2026-01-02T00:00:00.123000+00:00")
    );
    assert_eq!(
        newest.updated_at.as_deref(),
        Some("2026-01-03T00:00:00+00:00")
    );
    let info = newest
        .search_tool_info
        .as_ref()
        .expect("the search tool info");
    assert_eq!(info.len(), 1);
    assert_eq!(
        info.get("source"),
        Some(&JsonValue::String(String::from("seed")))
    );
    let older = tools.get(1).expect("second search tool");
    assert_eq!(older.search_tool_id.as_deref(), Some("tool-old"));
    assert_eq!(older.search_tool_name, "old-search");
    assert_eq!(older.litellm_params.search_provider, "duckduckgo");
    assert!(older.litellm_params.api_key.is_none());
    assert_eq!(older.litellm_params.api_base, None);
    assert_eq!(older.litellm_params.timeout, None);
    assert_eq!(older.litellm_params.max_retries, None);
    assert_eq!(older.search_tool_info, None);
    assert_eq!(
        older.created_at.as_deref(),
        Some("2026-01-01T00:00:00+00:00")
    );
    assert_eq!(
        older.updated_at.as_deref(),
        Some("2026-01-01T00:00:00+00:00")
    );
    case.close().await;
}

#[tokio::test]
async fn tool_policy_sync_loads_policies_and_blocked_tools() {
    let case = Case::start().await;
    case.seed(TOOL_POLICY_SEED).await;
    let harness = build_harness(Arc::new(case.store.clone()));
    harness.rows.sync_tool_policy_from_db().await.unwrap();
    {
        let registry = harness.tool_policies.lock().unwrap();
        assert!(registry.initialized);
        assert_eq!(
            registry.input_policies.get("search"),
            Some(&ToolInputPolicy::Trusted)
        );
        assert_eq!(
            registry.input_policies.get("write"),
            Some(&ToolInputPolicy::Blocked)
        );
        assert_eq!(
            registry.output_policies.get("search"),
            Some(&ToolOutputPolicy::Trusted)
        );
        assert_eq!(
            registry.output_policies.get("write"),
            Some(&ToolOutputPolicy::Untrusted)
        );
        assert_eq!(
            registry.blocked_tools_by_permission.get("perm-1"),
            Some(&words(&["write", "delete"]))
        );
        assert_eq!(
            registry
                .blocked_tools_by_permission
                .get("perm-2")
                .map(Vec::len),
            Some(0)
        );
        assert_eq!(registry.blocked_tools_by_permission.len(), 2);
        drop(registry);
    };
    case.close().await;
}

#[tokio::test]
async fn loaders_report_the_missing_connection_and_poll_keeps_the_handler_empty() {
    let harness = build_harness(Arc::new(PostgresStore { pool: None }));
    harness.rows.sync_guardrails_from_db().await;
    assert!(
        harness
            .guardrails
            .handler()
            .read()
            .await
            .list_in_memory_guardrails()
            .is_empty()
    );
    assert!(
        harness
            .rows
            .sync_policies_from_db()
            .await
            .unwrap_err()
            .to_string()
            .contains("No DB Connected")
    );
    assert!(
        harness
            .rows
            .sync_attachments_from_db()
            .await
            .unwrap_err()
            .to_string()
            .contains("No DB Connected")
    );
    assert_eq!(
        harness
            .rows
            .get_all_agents_from_db()
            .await
            .unwrap_err()
            .to_string(),
        "Error getting agents from DB: No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys"
    );
    assert_eq!(
        harness
            .rows
            .get_all_prompts_from_db()
            .await
            .unwrap_err()
            .to_string(),
        "No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys"
    );
    assert!(
        harness
            .rows
            .get_all_search_tools_from_db()
            .await
            .unwrap_err()
            .to_string()
            .starts_with("Error getting search tools from DB: No DB Connected.")
    );
    assert!(
        harness
            .rows
            .sync_tool_policy_from_db()
            .await
            .unwrap_err()
            .to_string()
            .contains("No DB Connected")
    );
}
