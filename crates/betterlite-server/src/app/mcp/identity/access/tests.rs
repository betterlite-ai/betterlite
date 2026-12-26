#![cfg(test)]

use crate::app::mcp::toolsets::cache::AuthToolsetCache;
use crate::routes::tests::{empty_config, state_for};
use betterlite_mcp::allowed_union::{CacheValue, ToolsetCache as _};
use betterlite_mcp::toolset_cache::invalidate::invalidate_toolset_cache;
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::Arc;

#[tokio::test]
async fn invalidation() {
    let state = state_for(&empty_config());
    let cache = AuthToolsetCache {
        cache: Arc::clone(&state.shared.auth_cache),
    };
    let key = "toolset_perms:docs";
    let value = CacheValue::Permissions(BTreeMap::from([(
        "server".to_owned(),
        vec!["search".to_owned()],
    )]));
    cache.set(key, value.clone(), 60).await.unwrap();
    assert_eq!(cache.get(key).await.unwrap(), Some(value));
    invalidate_toolset_cache(&cache, Some("docs"));
    assert_eq!(cache.get(key).await.unwrap(), None);
}

use super::{LiveAccessibleSources, View};
use crate::app::mcp::state::McpState;
use crate::routes::tests::{ReplicaPair, state_over};
use crate::state::ServerState;
use betterlite_auth::admitted_user::{ReadFault, TeamLimits as _, UserReads};
use betterlite_auth::auth_key_validation::constructed_identity;
use betterlite_auth::managed_admission::managed_token;
use betterlite_auth::request_quota_view::{RequestQuotaViewExt as _, ServerOnlyFields};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::fixtures::admitted_subject;
use betterlite_auth::ui_session_identity::UiSessionTeams;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::access::{AccessScope, RegistryReads};
use betterlite_mcp::allowed_union::GrantSource as _;
use betterlite_mcp::auth::object_permission_hydration::principal::user_object_permission_id;
use betterlite_mcp::auth::object_permission_hydration::reads::{
    CachedLink, ObjectPermissionReads as _,
};
use betterlite_mcp::ceilings::live::AdmissionMarkReads as _;
use betterlite_mcp::oauth_identity_binding::ActiveUserEmail as _;
use betterlite_mcp::registry::resolution::ServerAccessCheck as _;
use betterlite_mcp::server_grants::RegistryGrantReads;
use betterlite_mcp::ui_session::ContextServers as _;
use betterlite_server_mcp::mcp::management_server_access::AccessibleServerSources as _;

async fn load_docs(state: &Arc<ServerState>) -> String {
    let registry = &state.shared.mcp_registry;
    let config: JsonValue =
        serde_json::from_str(r#"{"docs":{"url":"https://docs.test/mcp","transport":"http"}}"#)
            .unwrap();
    registry
        .load_servers_from_config(&config, None)
        .await
        .unwrap();
    let live = registry.servers.read().await;
    let server = live.get_registry().into_iter().next().unwrap();
    registry
        .owners
        .write()
        .unwrap()
        .mapping
        .insert("lookup".to_owned(), server.fields.name.clone());
    server.fields.server_id.clone()
}

#[tokio::test]
async fn admin_servers() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let id = load_docs(&state).await;
    let callers = mcp.identity.callers.as_ref().unwrap();
    let sources = &callers.sources;
    let admin = constructed_identity(None, Some(UserRole::ProxyAdmin), None).unwrap();
    let contexts = sources.effective_auth_contexts(&admin).await.unwrap();
    assert_eq!(contexts.len(), 1);
    let rows = sources.allowed_server_tables(&admin).await.unwrap();
    let row = rows.first().unwrap();
    assert_eq!(row.server_id, id);
    assert!(row.is_config.0);
    let ids = sources.allowed_servers(&admin).await.unwrap();
    assert_eq!(ids.first(), Some(&id));
    assert!(callers.server_access.can_access(&admin, &id).await.unwrap());
    assert!(
        !callers
            .server_access
            .can_access(&admin, "absent")
            .await
            .unwrap()
    );
    let data = sources.snapshot().await.unwrap();
    let models = data.models();
    let scope = &data.view(&models);
    assert!(scope.admin_unscoped(Some(&admin)).await.unwrap());
    assert!(!scope.admin_unscoped(None).await.unwrap());
    assert!(!scope.has_database());
    assert!(!UiSessionTeams::has_database(&sources.users));
    assert!(sources.team_rpm_limits(&admin).await.is_none());
}

#[tokio::test]
async fn registry_reads() {
    let state = state_for(&empty_config());
    let id = load_docs(&state).await;
    let mcp = McpState::shared(&state);
    let sources = &mcp.identity.callers.as_ref().unwrap().sources;
    let data = sources.snapshot().await.unwrap();
    let models = data.models();
    let scope = &data.view(&models);
    let names = ["docs".to_owned()];
    let ids = vec![id.clone()];
    assert_eq!(
        RegistryReads::expand_permission_list(&scope, &names).unwrap(),
        ids
    );
    assert_eq!(scope.registry_server_ids().await, ids);
    assert_eq!(
        RegistryGrantReads::expand_permission_list(&scope, &names).await,
        ids
    );
    let tools = vec!["lookup".to_owned()];
    let permissions = BTreeMap::from([("docs".to_owned(), tools.clone())]);
    assert_eq!(
        scope
            .expand_tool_permissions(Some(&permissions))
            .await
            .get(&id),
        Some(&tools)
    );
    assert_eq!(scope.server_id_for_tool("lookup").unwrap(), Some(id));
    let caller = admitted_subject(BTreeMap::new(), None, false).unwrap();
    assert!(scope.admission_marks(&caller).admitted_user_subject);
    assert!(
        scope
            .access(Some(&caller))
            .await
            .unwrap()
            .server_ids
            .is_empty()
    );
}

#[rstest]
#[case::empty("", CachedLink::NoUsableLink)]
#[case::user_absent("__user_no_mcp_permission__", CachedLink::NoPermission)]
#[case::agent_absent("__agent_no_mcp_permission__", CachedLink::NoPermission)]
#[case::named("abc", CachedLink::Id("abc".to_owned()))]
#[tokio::test]
async fn cached_links(#[case] value: &str, #[case] expected: CachedLink) {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let sources = &mcp.identity.callers.as_ref().unwrap().sources;
    let data = sources.snapshot().await.unwrap();
    let models = data.models();
    let scope = &data.view(&models);
    scope
        .store_link("mcp-link", value, scope.management_ttl())
        .await
        .unwrap();
    assert_eq!(scope.cached_link("mcp-link").await.unwrap(), expected);
}

#[rstest]
#[case::clear(vec!["docs".to_owned(), "search".to_owned()], Vec::new())]
#[case::populate(Vec::new(), vec!["docs".to_owned(), "search".to_owned()])]
#[tokio::test]
async fn submitted_servers_cache(#[case] initial: Vec<String>, #[case] updated: Vec<String>) {
    let state = state_for(&empty_config());
    let cache = AuthToolsetCache {
        cache: Arc::clone(&state.shared.auth_cache),
    };
    let key = "byom_submitted_servers:alice";
    assert_eq!(cache.get(key).await.unwrap(), None);
    let first = CacheValue::Submitted(initial);
    cache.set(key, first.clone(), 60).await.unwrap();
    assert_eq!(cache.get(key).await.unwrap(), Some(first));
    let replacement = CacheValue::Submitted(updated);
    cache.set(key, replacement.clone(), 60).await.unwrap();
    assert_eq!(cache.get(key).await.unwrap(), Some(replacement));
}

#[tokio::test]
async fn permission_link_shapes() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let sources = &mcp.identity.callers.as_ref().unwrap().sources;
    let data = sources.snapshot().await.unwrap();
    let models = data.models();
    let scope = &data.view(&models);
    let key = "user_object_permission_id:alice";
    let cache = &sources.access.cache;
    assert_eq!(
        scope.cached_link(key).await.unwrap(),
        CachedLink::NoUsableLink
    );
    cache
        .set(key, CacheValue::Submitted(Vec::new()), 60)
        .await
        .unwrap();
    assert_eq!(
        scope.cached_link(key).await.unwrap(),
        CachedLink::NoUsableLink
    );
    scope.store_link(key, "docs-policy", 60.0).await.unwrap();
    assert_eq!(cache.get(key).await.unwrap(), None);
    let linked = user_object_permission_id(&scope, "alice", false)
        .await
        .unwrap();
    assert_eq!(linked.as_deref(), Some("docs-policy"));
}

#[tokio::test]
async fn links() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let sources = &mcp.identity.callers.as_ref().unwrap().sources;
    let data = sources.snapshot().await.unwrap();
    let models = data.models();
    let scope = &data.view(&models);
    let ttl = scope.management_ttl();
    assert_eq!(
        ttl.to_bits(),
        state.shared.auth_cache.management_object_ttl().to_bits()
    );
    scope.team_permission("missing", true).await.unwrap_err();
    scope.permission("missing", true).await.unwrap_err();
    assert_eq!(
        sources
            .users
            .object_permission("missing", true)
            .await
            .unwrap_err(),
        ReadFault::Refused
    );
    assert_eq!(
        scope
            .user_object_permission_link("missing", true)
            .await
            .unwrap_err()
            .to_string(),
        "MCP user lookup refused"
    );
    sources.users.user_teams("missing", true).await.unwrap_err();
    scope
        .org_object_permission_link("missing")
        .await
        .unwrap_err();
    assert_eq!(
        scope.agent_object_permission_link("bot").await.unwrap(),
        None
    );
}

#[rstest]
#[case::unavailable(ReadFault::DatabaseUnavailable { message: "offline".to_owned() }, "offline")]
#[case::other(ReadFault::Other("bad row".to_owned()), "bad row")]
#[case::refused(ReadFault::Refused, "MCP user lookup refused")]
fn link_errors(#[case] fault: ReadFault, #[case] expected: &str) {
    assert_eq!(super::permissions::link_error(fault).to_string(), expected);
}

const SEED: &str = r#"
INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id,mcp_servers)
VALUES ('team-policy', ARRAY['docs']),('agent-policy', ARRAY['docs']),('end-policy', ARRAY['docs']);
INSERT INTO "LiteLLM_UserTable" (user_id,user_email,teams) VALUES ('alice','alice@example.com',ARRAY['writing']);
INSERT INTO "LiteLLM_UserTable" (user_id,object_permission_id) VALUES ('editor','team-policy');
INSERT INTO "LiteLLM_TeamTable" (team_id,members,members_with_roles,metadata,object_permission_id)
VALUES ('writing',ARRAY['alice'],'[{"user_id":"alice","role":"user"}]','{"mcp_rpm_limit":{"docs":7}}','team-policy');
INSERT INTO "LiteLLM_EndUserTable" (user_id,object_permission_id) VALUES ('client','end-policy');
INSERT INTO "LiteLLM_AgentsTable" (agent_id,agent_name,agent_card_params,object_permission_id,created_by,updated_by)
VALUES ('bot','Bot','{}','agent-policy','alice','alice'),
       ('unassigned','Unassigned','{}',NULL,'alice','alice');
"#;

fn autonomous() -> UserAPIKeyAuth {
    let agent = serde_json::from_str(r#"{"agent_id":"bot"}"#).unwrap();
    let mut auth = managed_token(agent, None).unwrap();
    let policy =
        serde_json::from_str(r#"{"agent_id":"bot","agent_name":"Bot","agent_card_params":{}}"#)
            .unwrap();
    auth.attach_server_only_fields(ServerOnlyFields {
        invoked_agent_id: None,
        source_team_rpm_limits: None,
        invoked_agent_policy: None,
        managed_agent_policy: Some(policy),
    });
    auth
}

#[tokio::test]
async fn grants() {
    let pair = ReplicaPair::open().await;
    pair.seed(SEED).await;
    let state = state_over(&empty_config(), Some(pair.stores.clone()));
    let mcp = McpState::shared(&state);
    let callers = mcp.identity.callers.as_ref().unwrap();
    assert!(UserReads::has_database(&callers.users));
    assert!(UiSessionTeams::has_database(&callers.users));
    assert_eq!(
        callers.active_user_email("alice").await.as_deref(),
        Some("alice@example.com")
    );
    assert_eq!(
        callers
            .users
            .user_teams("alice", true)
            .await
            .unwrap()
            .unwrap(),
        ["writing"]
    );
    subject_grants(&callers.sources).await;
    pair.close().await;
}

async fn subject_grants(sources: &LiveAccessibleSources) {
    let data = sources.snapshot().await.unwrap();
    let models = data.models();
    let scope = &data.view(&models);
    assert!(scope.has_database());
    assert!(data.rows.is_some());
    let user = scope
        .user_object_permission_link("alice", true)
        .await
        .unwrap();
    assert_eq!(user, None);
    let editor = scope
        .user_object_permission_link("editor", false)
        .await
        .unwrap();
    assert_eq!(editor.as_deref(), Some("team-policy"));
    Box::pin(agent_grants(scope)).await;
    let client = scope.end_user_entitlement("client").await.unwrap().unwrap();
    assert_eq!(client.object_permission_id.as_deref(), Some("end-policy"));
    let member = admitted_subject(
        serde_json::from_str(r#"{"user_id":"alice"}"#).unwrap(),
        None,
        true,
    )
    .unwrap();
    let limits = sources.team_rpm_limits(&member).await.unwrap();
    assert_eq!(
        limits,
        BTreeMap::from([(
            "writing".to_owned(),
            BTreeMap::from([("docs".to_owned(), 7_i64)])
        )])
    );
}

async fn agent_grants(scope: &View<'_>) {
    let agent = scope.agent_object_permission_link("bot").await.unwrap();
    assert_eq!(agent.as_deref(), Some("agent-policy"));
    let unassigned = scope
        .agent_object_permission_link("unassigned")
        .await
        .unwrap();
    assert_eq!(unassigned, None);
    let absent = scope.agent_object_permission_link("missing").await.unwrap();
    assert_eq!(absent, None);
    let caller = autonomous();
    assert_eq!(
        scope.managed_servers(Some(&caller)).await.unwrap(),
        ["docs"]
    );
    let access = scope.access(Some(&caller)).await.unwrap();
    assert_eq!(access.scope, AccessScope::Scoped);
    assert_eq!(access.server_ids, ["docs"]);
}

#[tokio::test]
async fn toolsets() {
    let pair = ReplicaPair::open().await;
    let state = state_over(&empty_config(), Some(pair.stores.clone()));
    let mcp = McpState::shared(&state);
    let sources = &mcp.identity.callers.as_ref().unwrap().sources;
    let data = sources.snapshot().await.unwrap();
    let models = data.models();
    let scope = &data.view(&models);
    let cache = &sources.access.cache;
    let key = "toolset_perms:news";
    let grants = BTreeMap::from([("docs".to_owned(), vec!["read".to_owned()])]);
    cache
        .set(key, CacheValue::Permissions(grants.clone()), 60)
        .await
        .unwrap();
    let names = ["news".to_owned()];
    assert_eq!(
        scope.resolve_toolset_scope(&names, false).await.unwrap(),
        grants
    );
    assert_eq!(
        scope.resolve_toolset_grants(&names, false).await.unwrap(),
        grants
    );
    cache.delete(key).await.unwrap();
    assert_eq!(cache.get(key).await.unwrap(), None);
    pair.close().await;
}

use betterlite_cache::backend::memory::MemoryCacheOps as _;

#[tokio::test]
async fn permission_expiries() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let sources = &mcp.identity.callers.as_ref().unwrap().sources;
    let data = sources.snapshot().await.unwrap();
    let models = data.models();
    let scope = &data.view(&models);
    let cache = &sources.access.cache;
    let grants = CacheValue::Permissions(BTreeMap::new());
    cache
        .set("toolset_perms:long", grants.clone(), 3600)
        .await
        .unwrap();
    cache.set("toolset_perms:short", grants, 60).await.unwrap();
    scope.store_link("long", "policy", 3600.0).await.unwrap();
    scope.store_link("short", "policy", 60.0).await.unwrap();
    let memory = state.shared.auth_cache.in_memory_cache_for("long");
    let entries = memory.ttl_entries().unwrap();
    let expiry = |name: &str| entries.iter().find(|(key, _)| key == name).unwrap().1;
    assert!(expiry("toolset_perms:long") > expiry("toolset_perms:short"));
    assert!(expiry("long") > expiry("short"));
}

#[tokio::test]
async fn fresh_user_read_skips_cache() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let users = &mcp.identity.callers.as_ref().unwrap().users;
    let row = serde_json::from_str(r#"{"user_id":"cached"}"#).unwrap();
    users
        .lookup
        .cache
        .write("cached", &row, 60.0)
        .await
        .unwrap();
    let cached = users.user_by_id("cached", false).await.unwrap().unwrap();
    assert_eq!(cached.user_id, "cached");
    assert_eq!(
        users.user_by_id("cached", true).await.unwrap_err(),
        ReadFault::Refused
    );
}
