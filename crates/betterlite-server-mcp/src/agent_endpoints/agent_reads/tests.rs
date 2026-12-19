#![cfg(test)]

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_access::reads::{GrantSources, HumanSources, TargetAgents};
use betterlite_auth::agent_access::resolver::AgentAccessResolver;
use betterlite_auth::agent_access_groups::access::AgentAccess;
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::identity::AgentIdentityFailure;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::management_rbac::{FeatureSwitches, Settings as FeatureSettings};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_base::management_admins::scope::AdminCaller;
use betterlite_server_base::management_rbac::FeatureName;
use betterlite_server_base::management_rbac::guard::AdminPrivileges;
use rust_decimal::Decimal;
use secrecy::SecretString;

use self::support::Database;
use super::access::{AgentAccessPolicy as _, AgentRegistryAccess};
use super::features::{AgentFeatureError, AgentFeatureGate as _, StoreAgentFeatureGate};
use super::postgres::PgAgentReads;
use super::{AgentKeyRow, AgentReads as _, AgentSpendRow};

fn ids(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn reads_without_a_store() -> PgAgentReads {
    PgAgentReads { store: None }
}

fn reads_over_a_store_without_a_pool() -> PgAgentReads {
    let store = PostgresStore { pool: None };
    PgAgentReads {
        store: Some(Arc::new(store)),
    }
}

fn reads_over(database: &Database) -> PgAgentReads {
    PgAgentReads {
        store: Some(Arc::new(database.store())),
    }
}

#[test]
fn has_database_follows_the_configured_store() {
    assert!(!reads_without_a_store().has_database());
    assert!(reads_over_a_store_without_a_pool().has_database());
}

#[tokio::test]
async fn an_empty_id_list_answers_empty_before_any_session() {
    let reads = reads_over_a_store_without_a_pool();
    assert!(reads.spend_rows(&[]).await.unwrap().is_empty());
    assert!(reads.key_rows(&[]).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_missing_store_answers_the_no_database_text() {
    let reads = reads_without_a_store();
    assert_eq!(
        reads
            .spend_rows(&ids(&["agent-1"]))
            .await
            .unwrap_err()
            .to_string(),
        "no database is connected"
    );
    assert_eq!(
        reads
            .key_rows(&ids(&["agent-1"]))
            .await
            .unwrap_err()
            .to_string(),
        "no database is connected"
    );
    assert_eq!(
        reads.agent_row("agent-1").await.unwrap_err().to_string(),
        "no database is connected"
    );
}

#[tokio::test]
async fn spend_rows_read_only_the_named_agents() {
    let database = Database::start().await;
    database
        .run(
            r#"INSERT INTO "LiteLLM_AgentsTable"
                   (agent_id, agent_name, agent_card_params, spend, created_by, updated_by)
               VALUES ('agent-1', 'one', '{}'::jsonb, 1.25, 'creator', 'creator'),
                      ('agent-2', 'two', '{}'::jsonb, 2.5, 'creator', 'creator'),
                      ('agent-3', 'three', '{}'::jsonb, 3.75, 'creator', 'creator');"#,
        )
        .await;
    let mut rows = reads_over(&database)
        .spend_rows(&ids(&["agent-1", "agent-3"]))
        .await
        .unwrap();
    rows.sort_by(|left, right| left.agent_id.cmp(&right.agent_id));
    assert_eq!(
        rows,
        vec![
            AgentSpendRow {
                agent_id: String::from("agent-1"),
                spend: 1.25,
            },
            AgentSpendRow {
                agent_id: String::from("agent-3"),
                spend: 3.75,
            },
        ]
    );
    database.close().await;
}

#[tokio::test]
async fn key_rows_read_only_the_exposed_columns() {
    let database = Database::start().await;
    database
        .run(
            r#"INSERT INTO "LiteLLM_VerificationToken"
                   (token, key_alias, key_name, agent_id, spend, user_id, metadata)
               VALUES ('hashed-1', 'alias-1', 'name-1', 'agent-1', 9.5, 'user-1', '{"team":"secret"}'),
                      ('hashed-2', NULL, NULL, 'agent-2', 0.0, NULL, '{}'),
                      ('hashed-3', 'alias-3', NULL, NULL, 1.0, NULL, '{}');"#,
        )
        .await;
    let mut rows = reads_over(&database)
        .key_rows(&ids(&["agent-1", "agent-2", "agent-3"]))
        .await
        .unwrap();
    rows.sort_by(|left, right| left.token.cmp(&right.token));
    assert_eq!(
        rows,
        vec![
            AgentKeyRow {
                agent_id: String::from("agent-1"),
                token: String::from("hashed-1"),
                key_alias: Some(String::from("alias-1")),
                key_name: Some(String::from("name-1")),
            },
            AgentKeyRow {
                agent_id: String::from("agent-2"),
                token: String::from("hashed-2"),
                key_alias: None,
                key_name: None,
            },
        ]
    );
    database.close().await;
}

#[tokio::test]
async fn agent_row_decodes_the_object_permission_and_identity() {
    let database = Database::start().await;
    database
        .run(
            r#"INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id, mcp_servers, agents)
               VALUES ('perm-1', ARRAY['server-a'], ARRAY['agent-1']);
               INSERT INTO "LiteLLM_AgentsTable"
                   (agent_id, agent_name, agent_card_params, object_permission_id, spend,
                    created_by, updated_by)
               VALUES ('agent-1', 'support', '{}'::jsonb, 'perm-1', 4.5, 'creator', 'creator');
               INSERT INTO "LiteLLM_AgentIdentity"
                   (agent_id, provider, issuer, tenant_id, client_id, revision)
               VALUES ('agent-1', 'microsoft_entra', 'https://login.example/v2.0',
                       '550e8400-e29b-41d4-a716-446655440000',
                       '550e8400-e29b-41d4-a716-446655440001', 'rev-1');"#,
        )
        .await;
    let agent = reads_over(&database)
        .agent_row("agent-1")
        .await
        .unwrap()
        .expect("the stored agent");
    assert_eq!(agent.agent_id, "agent-1");
    assert_eq!(agent.spend, Some(Decimal::new(45, 1)));
    assert!(agent.identity.is_some());
    assert_eq!(
        agent
            .object_permission
            .as_ref()
            .and_then(|permission| permission.mcp_servers.as_ref()),
        Some(&Some(vec![String::from("server-a")]))
    );
    database.close().await;
}

#[tokio::test]
async fn agent_row_answers_none_for_a_missing_agent() {
    let database = Database::start().await;
    let agent = reads_over(&database).agent_row("missing").await.unwrap();
    assert!(agent.is_none());
    database.close().await;
}

#[tokio::test]
async fn agent_row_wraps_an_unreadable_row() {
    let database = Database::start().await;
    database
        .run(
            r#"INSERT INTO "LiteLLM_AgentsTable"
                   (agent_id, agent_name, agent_card_params, created_by, updated_by)
               VALUES ('agent-1', 'support', '{}'::jsonb, 'creator', 'creator');
               INSERT INTO "LiteLLM_AgentIdentity"
                   (agent_id, provider, issuer, tenant_id, client_id, revision)
               VALUES ('agent-1', 'microsoft_entra', 'https://login.example/v2.0',
                       'sentinel-tenant', '550e8400-e29b-41d4-a716-446655440001', 'rev-1');"#,
        )
        .await;
    let error = reads_over(&database)
        .agent_row("agent-1")
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "the agent identity row is unreadable");
    database.close().await;
}

struct FakeGrants {
    granted: BTreeSet<String>,
}

impl GrantSources for FakeGrants {
    fn key_team_access(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
        _strict: bool,
    ) -> impl Future<Output = Result<AgentAccess, AgentAccessError>> + Send {
        ready(Ok(AgentAccess::Restricted(self.granted.clone())))
    }

    fn caller_access(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
        _strict: bool,
    ) -> impl Future<Output = Result<AgentAccess, AgentAccessError>> + Send {
        ready(Ok(AgentAccess::Restricted(self.granted.clone())))
    }

    fn key_access_strict(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<AgentAccess, AgentAccessError>> + Send {
        ready(Ok(AgentAccess::Restricted(self.granted.clone())))
    }

    fn access_group_ceiling(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
        _strict: bool,
    ) -> impl Future<Output = Result<Option<BTreeSet<String>>, AgentAccessError>> + Send {
        ready(Ok(None))
    }

    fn managed_ceilings(
        &self,
        _agent_id: &str,
        _access_group_ids: &[String],
    ) -> impl Future<Output = Result<Vec<BTreeSet<String>>, AgentAccessError>> + Send {
        ready(Ok(Vec::new()))
    }
}

struct FakeTargets;

impl TargetAgents for FakeTargets {
    fn has_database(&self) -> bool {
        false
    }

    fn agent(
        &self,
        _agent_id: &str,
    ) -> impl Future<Output = Result<Option<PolicyAgent>, AgentIdentityFailure>> + Send {
        ready(Ok(None))
    }
}

struct FakeHumans;

impl HumanSources for FakeHumans {
    fn reload_admitted_key(
        &self,
        _key_hash: &SecretString,
        _check_db_only: bool,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, AgentAccessError>> + Send {
        ready(Err(AgentAccessError::PolicyUnavailable))
    }

    fn reload_admitted_user(
        &self,
        _user_id: &str,
        _requires_fresh_policy: bool,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, AgentAccessError>> + Send {
        ready(Err(AgentAccessError::PolicyUnavailable))
    }

    fn admitted_subject_sources(
        &self,
        _human: &UserAPIKeyAuth,
        _allowed_team_ids: Option<&BTreeSet<String>>,
    ) -> impl Future<Output = Result<Vec<UserAPIKeyAuth>, AgentAccessError>> + Send {
        ready(Err(AgentAccessError::PolicyUnavailable))
    }

    fn effective_contexts(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<UserAPIKeyAuth>, AgentAccessError>> + Send {
        ready(Err(AgentAccessError::PolicyUnavailable))
    }
}

fn policy_agent(agent_id: &str) -> PolicyAgent {
    let text =
        format!(r#"{{"agent_id":"{agent_id}","agent_name":"planner","agent_card_params":{{}}}}"#);
    serde_json::from_str(&text).unwrap()
}

fn proxy_admin() -> UserAPIKeyAuth {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    fields.insert(
        String::from("user_role"),
        JsonData::String(String::from("proxy_admin")),
    );
    fields.insert(
        String::from("api_key"),
        JsonData::String(String::from("sk-test")),
    );
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn access_resolver(granted: &[&str]) -> AgentAccessResolver<FakeGrants, FakeTargets, FakeHumans> {
    let registry = AgentRegistry::default();
    registry.register_agent(policy_agent("agent-1"));
    AgentAccessResolver {
        registry: Arc::new(registry),
        grants: FakeGrants {
            granted: granted.iter().map(|id| (*id).to_owned()).collect(),
        },
        targets: FakeTargets,
        humans: FakeHumans,
    }
}

#[test]
fn the_registry_adapter_answers_ids_and_lookups() {
    let registry = AgentRegistry::default();
    registry.register_agent(policy_agent("agent-1"));
    assert_eq!(
        AgentRegistryAccess::ids_for_agent(&registry, "agent-1"),
        BTreeSet::from([String::from("agent-1")])
    );
    assert!(AgentRegistryAccess::get_agent_by_id(&registry, "agent-1").is_some());
    assert!(AgentRegistryAccess::get_agent_by_id(&registry, "missing").is_none());
}

#[tokio::test]
async fn the_resolver_adapter_lists_the_registry_agents_for_a_proxy_admin() {
    let resolver = access_resolver(&[]);
    let agents = resolver.accessible(&proxy_admin()).await.unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].agent_id, "agent-1");
}

#[tokio::test]
async fn the_resolver_adapter_answers_the_grant_for_allowed() {
    let auth = proxy_admin();
    let granting = access_resolver(&["agent-1"]);
    assert!(granting.allowed("agent-1", &auth).await.unwrap());
    let refusing = access_resolver(&[]);
    assert!(!refusing.allowed("agent-1", &auth).await.unwrap());
}

struct FakePrivileges {
    granted: bool,
}

#[async_trait]
impl AdminPrivileges for FakePrivileges {
    type Failure = Infallible;

    async fn has_admin_privileges(&self, _caller: &AdminCaller<'_>) -> Result<bool, Infallible> {
        Ok(self.granted)
    }
}

fn store_gate(settings: FeatureSettings, granted: bool) -> StoreAgentFeatureGate {
    StoreAgentFeatureGate {
        settings,
        privileges: Arc::new(FakePrivileges { granted }),
    }
}

fn caller_principal(role: &str) -> Principal {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    fields.insert(String::from("user_role"), JsonData::String(role.to_owned()));
    fields.insert(
        String::from("api_key"),
        JsonData::String(String::from("sk-test")),
    );
    fields.insert(
        String::from("user_id"),
        JsonData::String(String::from("user-1")),
    );
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    Principal {
        principal_type: PrincipalType::Human,
        subject: String::from("caller"),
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
        source_key: SourceKey(Some(auth)),
    }
}

fn agents_disabled(team_admins_allowed: bool) -> FeatureSettings {
    FeatureSettings {
        agents: FeatureSwitches {
            disabled: true,
            team_admins_allowed,
        },
        vector_stores: FeatureSwitches::default(),
    }
}

#[tokio::test]
async fn a_disabled_feature_refuses_a_non_admin() {
    let gate = store_gate(agents_disabled(false), false);
    match gate.check(&caller_principal("internal_user")).await {
        Err(AgentFeatureError::Denied(feature)) if *feature == FeatureName::Agents => {}
        other => panic!("expected a denial, got {other:?}"),
    }
}

#[tokio::test]
async fn a_disabled_feature_admits_a_granted_team_admin() {
    let gate = store_gate(agents_disabled(true), true);
    gate.check(&caller_principal("internal_user"))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_proxy_admin_passes_a_disabled_feature() {
    let gate = store_gate(agents_disabled(false), false);
    gate.check(&caller_principal("proxy_admin")).await.unwrap();
}
