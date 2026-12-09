use std::sync::{Arc, Mutex};

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::team_rows::team::TeamBase;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_base::audit_events::enums::AuditAction;
use betterlite_server_base::team_access::access::OrgRoles;
use betterlite_server_base::team_access::caller::TeamCaller;
use secrecy::ExposeSecret as _;

use super::super::access::check_key_admin_access;
use super::super::error::{ExceptionClass, KeyBlockError};
use super::super::ports::KeyBlockStore;
use super::super::request::{BlockKeyRequest, is_valid_api_key};
use super::super::service::{BlockDependencies, BlockRequest, set_blocked};
use super::support::{
    AuditHarness, FakeInvalidation, FakeOrgRoles, FakeTeams, ScriptedStore, audit_harness, caller,
    now, team, team_caller, token,
};
use crate::key_create_caller::CreateCaller;

// a 64-character hex digest is a valid key value, and hash_token_if_needed keeps it as given
const KEY_HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
// a well-formed digest no scripted store answers
const MISSING_HASH: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

fn json_value(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("a JSON value")
}

struct Fixture {
    store: ScriptedStore,
    database: bool,
    teams: FakeTeams,
    org_admins: Vec<(String, String)>,
    invalidation: FakeInvalidation,
    audit: AuditHarness,
}

impl Fixture {
    fn new(finds: Vec<Option<LiteLLMVerificationToken>>) -> Self {
        Self {
            store: ScriptedStore::new(finds),
            database: true,
            teams: FakeTeams::new(Vec::new()),
            org_admins: Vec::new(),
            invalidation: FakeInvalidation::ok(),
            audit: audit_harness(false),
        }
    }

    fn with_teams(mut self, teams: Vec<TeamBase<String>>) -> Self {
        self.teams = FakeTeams::new(teams);
        self
    }

    fn with_org_admins(mut self, admins: Vec<(String, String)>) -> Self {
        self.org_admins = admins;
        self
    }

    fn with_invalidation(mut self, invalidation: FakeInvalidation) -> Self {
        self.invalidation = invalidation;
        self
    }

    fn with_audit(mut self, audit: AuditHarness) -> Self {
        self.audit = audit;
        self
    }

    fn with_audit_probe(mut self, probe: Arc<Mutex<usize>>) -> Self {
        self.store = self.store.with_audit_probe(probe);
        self
    }

    fn without_database(mut self) -> Self {
        self.database = false;
        self
    }

    async fn set(
        &self,
        request: &BlockRequest<'_>,
        caller: &CreateCaller,
        team_caller: &TeamCaller,
    ) -> Result<Option<LiteLLMVerificationToken>, KeyBlockError> {
        let store: Option<&dyn KeyBlockStore> = self.database.then_some(&self.store);
        let deps = BlockDependencies {
            store,
            teams: &self.teams,
            org_roles: org_roles(self.org_admins.clone()),
            audit: &self.audit.audit,
            invalidation: &self.invalidation,
            now: now(),
        };
        set_blocked(request, caller, team_caller, &deps).await
    }
}

fn org_roles(admins: Vec<(String, String)>) -> Arc<dyn OrgRoles> {
    Arc::new(FakeOrgRoles { admins })
}

fn request<'request>(
    key: &'request str,
    route: &'request str,
    blocked: bool,
) -> BlockRequest<'request> {
    BlockRequest {
        key,
        route,
        litellm_changed_by: None,
        blocked,
    }
}

fn assert_proxy(error: &KeyBlockError, code: &str, error_type: &str, param: &str, message: &str) {
    let exception = error.proxy_exception().expect("a proxy exception");
    assert_eq!(exception.code, code);
    assert_eq!(exception.error_type, error_type);
    assert_eq!(exception.param.as_deref(), Some(param));
    assert_eq!(exception.message, message);
    assert_eq!(error.class(), ExceptionClass::Proxy);
    assert_eq!(error.http(), None);
}

#[test]
fn block_key_format_boundaries() {
    let hundred = format!("sk-{}", "a".repeat(97));
    let over = format!("sk-{}", "a".repeat(98));
    let hex64 = "a".repeat(64);
    let mixed_hex = format!("0123456789ABCDEFabcdef{}", "0".repeat(42));
    let short_hex = "a".repeat(63);
    let long_hex = "a".repeat(65);
    let wrong_hex = "g".repeat(64);
    assert_eq!(hundred.len(), 100);
    assert_eq!(over.len(), 101);
    assert_eq!(mixed_hex.len(), 64);
    let valid = [
        "sk-a",
        "sk-A_9-z",
        "sk-0123456789_-abcdefghij",
        hundred.as_str(),
        hex64.as_str(),
        mixed_hex.as_str(),
    ];
    assert!(valid.iter().all(|key| is_valid_api_key(key)));
    let invalid = [
        "",
        "ab",
        "sk-",
        "SK-abc",
        "sk-a.b",
        "sk-a b",
        "sk-a!",
        "sk-a/",
        over.as_str(),
        short_hex.as_str(),
        long_hex.as_str(),
        wrong_hex.as_str(),
    ];
    assert!(!invalid.iter().any(|key| is_valid_api_key(key)));
}

#[test]
fn block_request_requires_one_key() {
    let decoded: BlockKeyRequest =
        serde_json::from_str(r#"{"key": "sk-a", "extra": true}"#).expect("a valid body");
    assert_eq!(decoded.key, "sk-a");
    let missing = serde_json::from_str::<BlockKeyRequest>(r#"{"extra": true}"#).unwrap_err();
    assert!(missing.to_string().contains("missing field `key`"));
    let null = serde_json::from_str::<BlockKeyRequest>(r#"{"key": null}"#).unwrap_err();
    assert!(null.to_string().contains("invalid type: null"));
}

#[tokio::test]
async fn block_hash_case_preserved() {
    let uppercase = "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789";
    let expected_sk = hash_token("sk-case-Sensitive_Key");
    let fixture = Fixture::new(vec![Some(token(uppercase, None))]);
    let admin = caller("admin", Some("proxy_admin"), "hash-admin");
    fixture
        .set(
            &request(uppercase, "/key/block", true),
            &admin,
            &team_caller("admin", Some("proxy_admin")),
        )
        .await
        .expect("an uppercase digest is used as given");
    assert_eq!(
        fixture.store.find_calls.lock().expect("a lock")[0],
        uppercase
    );

    let raw_fixture = Fixture::new(vec![Some(token(expected_sk.as_str(), None))]);
    raw_fixture
        .set(
            &request("sk-case-Sensitive_Key", "/key/block", true),
            &admin,
            &team_caller("admin", Some("proxy_admin")),
        )
        .await
        .expect("an sk- key is hashed first");
    let calls = raw_fixture.store.find_calls.lock().expect("a lock");
    assert_eq!(calls[0], expected_sk);
    assert_ne!(calls[0], "sk-case-Sensitive_Key");
}

#[tokio::test]
async fn block_proxy_admin() {
    let target = token(KEY_HASH, None);
    let fixture = Fixture::new(vec![Some(target)]);
    *fixture.store.updated.lock().expect("a lock") = Some(token(KEY_HASH, None));
    let admin = caller("admin", Some("proxy_admin"), "hash-admin");
    let outcome = fixture
        .set(
            &request(KEY_HASH, "/key/block", true),
            &admin,
            &team_caller("admin", Some("proxy_admin")),
        )
        .await
        .expect("the block succeeds");
    assert!(outcome.is_some());
    assert_eq!(fixture.store.update_count(), 1);
    assert!(fixture.store.updates.lock().expect("a lock")[0].1);
    assert_eq!(fixture.invalidation.call_count(), 1);
    assert_eq!(fixture.teams.load_count(), 0);
}

#[tokio::test]
async fn unblock_proxy_admin() {
    let target = token(KEY_HASH, None);
    let fixture = Fixture::new(vec![Some(target)]).with_audit(audit_harness(true));
    *fixture.store.updated.lock().expect("a lock") = Some(token(KEY_HASH, None));
    let admin = caller("admin", Some("proxy_admin"), "hash-admin");
    let outcome = fixture
        .set(
            &request(KEY_HASH, "/key/unblock", false),
            &admin,
            &team_caller("admin", Some("proxy_admin")),
        )
        .await
        .expect("the unblock succeeds");
    assert!(outcome.is_some());
    assert!(!fixture.store.updates.lock().expect("a lock")[0].1);
    let records = fixture.audit.records.lock().expect("a lock");
    assert_eq!(records[0].action, AuditAction::Unblocked);
    assert_eq!(
        records[0].updated_values,
        Some(JsonValue::Object(JsonMap::new()))
    );
}

#[tokio::test]
async fn block_team_admin() {
    let target = token(KEY_HASH, Some("t1"));
    let fixture = Fixture::new(vec![Some(target.clone()), Some(target)]).with_teams(vec![team(
        "t1",
        None,
        Some("u1"),
    )]);
    let member = caller("u1", Some("internal_user"), "hash-u1");
    let outcome = fixture
        .set(
            &request(KEY_HASH, "/key/block", true),
            &member,
            &team_caller("u1", Some("internal_user")),
        )
        .await
        .expect("a team admin may block");
    assert!(outcome.is_none());
    assert_eq!(fixture.store.find_count(), 2);
    assert_eq!(fixture.teams.load_count(), 1);
}

#[tokio::test]
async fn unblock_team_admin() {
    let target = token(KEY_HASH, Some("t1"));
    let fixture = Fixture::new(vec![Some(target.clone()), Some(target)]).with_teams(vec![team(
        "t1",
        None,
        Some("u1"),
    )]);
    let member = caller("u1", Some("internal_user"), "hash-u1");
    fixture
        .set(
            &request(KEY_HASH, "/key/unblock", false),
            &member,
            &team_caller("u1", Some("internal_user")),
        )
        .await
        .expect("a team admin may unblock");
    assert!(!fixture.store.updates.lock().expect("a lock")[0].1);
}

#[tokio::test]
async fn block_team_org_admin() {
    let target = token(KEY_HASH, Some("t1"));
    let fixture = Fixture::new(vec![Some(target.clone()), Some(target)])
        .with_teams(vec![team("t1", Some("o1"), None)])
        .with_org_admins(vec![(String::from("u2"), String::from("o1"))]);
    let member = caller("u2", Some("internal_user"), "hash-u2");
    fixture
        .set(
            &request(KEY_HASH, "/key/block", true),
            &member,
            &team_caller("u2", Some("internal_user")),
        )
        .await
        .expect("the team's org admin may block");
    assert_eq!(fixture.store.update_count(), 1);
}

#[tokio::test]
async fn unblock_team_org_admin() {
    let target = token(KEY_HASH, Some("t1"));
    let fixture = Fixture::new(vec![Some(target.clone()), Some(target)])
        .with_teams(vec![team("t1", Some("o1"), None)])
        .with_org_admins(vec![(String::from("u2"), String::from("o1"))]);
    let member = caller("u2", Some("internal_user"), "hash-u2");
    fixture
        .set(
            &request(KEY_HASH, "/key/unblock", false),
            &member,
            &team_caller("u2", Some("internal_user")),
        )
        .await
        .expect("the team's org admin may unblock");
    assert!(!fixture.store.updates.lock().expect("a lock")[0].1);
}

#[tokio::test]
async fn block_personal_owner_denied() {
    let fixture = Fixture::new(vec![Some(token(KEY_HASH, None))]);
    let owner = caller("owner", Some("internal_user"), "hash-owner");
    let error = fixture
        .set(
            &request(KEY_HASH, "/key/block", true),
            &owner,
            &team_caller("owner", Some("internal_user")),
        )
        .await
        .expect_err("a personal key's owner is not an admin");
    assert_eq!(error.class(), ExceptionClass::Http);
    assert_eq!(error.http(), Some((403, true)));
    assert_eq!(
        error.to_string(),
        "Only proxy admins, team admins, or org admins can call /key/block. user_role=internal_user, user_id=owner"
    );
    assert_eq!(fixture.store.update_count(), 0);
}

#[tokio::test]
async fn unblock_personal_owner_denied() {
    let fixture = Fixture::new(vec![Some(token(KEY_HASH, None))]);
    let owner = caller("owner", Some("internal_user"), "hash-owner");
    let error = fixture
        .set(
            &request(KEY_HASH, "/key/unblock", false),
            &owner,
            &team_caller("owner", Some("internal_user")),
        )
        .await
        .expect_err("a personal key's owner is not an admin");
    assert_eq!(error.http(), Some((403, true)));
    assert!(error.to_string().contains("/key/unblock"));
}

#[tokio::test]
async fn block_viewer_denied() {
    let fixture = Fixture::new(vec![Some(token(KEY_HASH, None))]);
    let viewer = caller("viewer", Some("proxy_admin_viewer"), "hash-viewer");
    let error = fixture
        .set(
            &request(KEY_HASH, "/key/block", true),
            &viewer,
            &team_caller("viewer", Some("proxy_admin_viewer")),
        )
        .await
        .expect_err("an admin viewer is not a proxy admin");
    assert_eq!(error.http(), Some((403, true)));
    assert!(error.to_string().contains("user_role=proxy_admin_viewer"));
}

#[tokio::test]
async fn unblock_viewer_denied() {
    let fixture = Fixture::new(vec![Some(token(KEY_HASH, None))]);
    let viewer = caller("viewer", Some("proxy_admin_viewer"), "hash-viewer");
    let error = fixture
        .set(
            &request(KEY_HASH, "/key/unblock", false),
            &viewer,
            &team_caller("viewer", Some("proxy_admin_viewer")),
        )
        .await
        .expect_err("an admin viewer is not a proxy admin");
    assert_eq!(error.http(), Some((403, true)));
}

#[tokio::test]
async fn block_missing_admin_vs_member() {
    let member_fixture = Fixture::new(vec![None]);
    let member = caller("u1", Some("internal_user"), "hash-u1");
    let member_error = member_fixture
        .set(
            &request(MISSING_HASH, "/key/block", true),
            &member,
            &team_caller("u1", Some("internal_user")),
        )
        .await
        .expect_err("the access check misses the target");
    assert_eq!(member_error.http(), Some((404, true)));
    assert_eq!(
        member_error.to_string(),
        format!("Key not found: {MISSING_HASH}")
    );

    let admin_fixture = Fixture::new(vec![None]);
    let admin = caller("admin", Some("proxy_admin"), "hash-admin");
    let admin_error = admin_fixture
        .set(
            &request(MISSING_HASH, "/key/block", true),
            &admin,
            &team_caller("admin", Some("proxy_admin")),
        )
        .await
        .expect_err("the second read misses the target");
    assert_proxy(
        &admin_error,
        "404",
        "not_found_error",
        "key",
        "Key not found.",
    );
}

// the source's `if target_key_row.team_id:` is truthiness; betterlite uses an explicit "" as given
#[tokio::test]
async fn block_empty_team_id_is_looked_up() {
    let target = token(KEY_HASH, Some(""));
    let fixture = Fixture::new(vec![Some(target)]);
    let member = caller("member", Some("internal_user"), "hash-member");
    let error = fixture
        .set(
            &request(KEY_HASH, "/key/block", true),
            &member,
            &team_caller("member", None),
        )
        .await
        .expect_err("the empty team id is looked up and missing");
    assert_eq!(error.class(), ExceptionClass::Http);
    assert_eq!(error.http(), Some((404, true)));
    assert_eq!(fixture.teams.load_count(), 1);
}

#[tokio::test]
async fn block_target_removed_between_reads() {
    let target = token(KEY_HASH, Some("t1"));
    let fixture =
        Fixture::new(vec![Some(target), None]).with_teams(vec![team("t1", None, Some("u1"))]);
    let member = caller("u1", Some("internal_user"), "hash-u1");
    let error = fixture
        .set(
            &request(KEY_HASH, "/key/block", true),
            &member,
            &team_caller("u1", Some("internal_user")),
        )
        .await
        .expect_err("the second read misses the target");
    assert_proxy(&error, "404", "not_found_error", "key", "Key not found.");
    assert_eq!(fixture.store.find_count(), 2);
}

#[tokio::test]
async fn block_no_database() {
    let fixture = Fixture::new(Vec::new()).without_database();
    let admin = caller("admin", Some("proxy_admin"), "hash-admin");
    let error = fixture
        .set(
            &request("sk-valid-key", "/key/block", true),
            &admin,
            &team_caller("admin", Some("proxy_admin")),
        )
        .await
        .expect_err("no database is a plain exception");
    assert_eq!(error.class(), ExceptionClass::Plain);
    assert_eq!(error.proxy_exception(), None);
    assert_eq!(error.http(), None);
    assert!(error.to_string().contains("DB not connected."));
}

#[tokio::test]
async fn block_permission_error_shape() {
    let fixture = Fixture::new(vec![None]);
    let member = caller("u1", Some("internal_user"), "hash-u1");
    let missing = fixture
        .set(
            &request(MISSING_HASH, "/key/block", true),
            &member,
            &team_caller("u1", Some("internal_user")),
        )
        .await
        .expect_err("the target is missing");
    assert_eq!(missing.proxy_exception(), None);
    assert_eq!(missing.http(), Some((404, true)));

    let owner_fixture = Fixture::new(vec![Some(token(KEY_HASH, None))]);
    let owner = caller("owner", Some("internal_user"), "hash-owner");
    let denied = owner_fixture
        .set(
            &request(KEY_HASH, "/key/block", true),
            &owner,
            &team_caller("owner", Some("internal_user")),
        )
        .await
        .expect_err("the owner lacks admin scope");
    assert_eq!(denied.proxy_exception(), None);
    assert_eq!(denied.http(), Some((403, true)));
    assert_eq!(denied.class(), ExceptionClass::Http);
}

#[tokio::test]
async fn block_audit_projection() {
    let target = token(KEY_HASH, None);
    let fixture = Fixture::new(vec![Some(target)]).with_audit(audit_harness(true));
    let mut admin = caller("u9", Some("proxy_admin"), "hash-u9");
    admin.metadata = Some(json_value(r#"{"allow_litellm_changed_by_header": true}"#));
    let mut block = request(KEY_HASH, "/key/block", true);
    block.litellm_changed_by = Some("delegated");
    fixture
        .set(&block, &admin, &team_caller("u9", Some("proxy_admin")))
        .await
        .expect("the block succeeds");
    let record = {
        let records = fixture.audit.records.lock().expect("a lock");
        assert_eq!(records.len(), 1);
        records[0].clone()
    };
    assert_eq!(record.action, AuditAction::Blocked);
    assert_eq!(record.id, "audit-id-1");
    assert_eq!(record.object_id, KEY_HASH);
    assert_eq!(record.changed_by.as_deref(), Some("delegated"));
    assert_eq!(
        record
            .changed_by_api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some(String::from("hash-u9"))
    );
    assert_eq!(record.table_name.as_str(), "LiteLLM_VerificationToken");
    assert_eq!(
        record.updated_values,
        Some(JsonValue::Object(JsonMap::new()))
    );
    let Some(JsonValue::Object(before)) = &record.before_value else {
        panic!("a row dump");
    };
    assert_eq!(
        before.get("user_id"),
        Some(&JsonValue::String(String::from("owner")))
    );
}

#[tokio::test]
async fn unblock_audit_projection() {
    let target = token(KEY_HASH, None);
    let fixture = Fixture::new(vec![Some(target)]).with_audit(audit_harness(true));
    let admin = caller("admin", Some("proxy_admin"), "hash-admin");
    fixture
        .set(
            &request(KEY_HASH, "/key/unblock", false),
            &admin,
            &team_caller("admin", Some("proxy_admin")),
        )
        .await
        .expect("the unblock succeeds");
    let records = fixture.audit.records.lock().expect("a lock");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].action, AuditAction::Unblocked);
    assert_eq!(records[0].object_id, KEY_HASH);
    assert_eq!(
        records[0].updated_values,
        Some(JsonValue::Object(JsonMap::new()))
    );
}

#[tokio::test]
async fn block_audit_before_write() {
    let target = token(KEY_HASH, None);
    let harness = audit_harness(true);
    let scheduled = Arc::clone(&harness.scheduled);
    let fixture = Fixture::new(vec![Some(target)])
        .with_audit(harness)
        .with_audit_probe(scheduled);
    let admin = caller("admin", Some("proxy_admin"), "hash-admin");
    fixture
        .set(
            &request(KEY_HASH, "/key/block", true),
            &admin,
            &team_caller("admin", Some("proxy_admin")),
        )
        .await
        .expect("the block succeeds");
    assert_eq!(
        *fixture.store.audit_count_at_update.lock().expect("a lock"),
        Some(1)
    );
    assert_eq!(fixture.audit.records.lock().expect("a lock").len(), 1);
}

#[tokio::test]
async fn block_settings_stamp() {
    let target = token(KEY_HASH, None);
    let fixture = Fixture::new(vec![Some(target)]);
    let admin = caller("admin", Some("proxy_admin"), "hash-admin");
    fixture
        .set(
            &request(KEY_HASH, "/key/block", true),
            &admin,
            &team_caller("admin", Some("proxy_admin")),
        )
        .await
        .expect("the block succeeds");
    let updates = fixture.store.updates.lock().expect("a lock");
    assert_eq!(updates[0].2, now());
}

#[tokio::test]
async fn block_null_update_result() {
    let target = token(KEY_HASH, None);
    let fixture = Fixture::new(vec![Some(target)]);
    let admin = caller("admin", Some("proxy_admin"), "hash-admin");
    let outcome = fixture
        .set(
            &request(KEY_HASH, "/key/block", true),
            &admin,
            &team_caller("admin", Some("proxy_admin")),
        )
        .await
        .expect("a null update result is still a success");
    assert!(outcome.is_none());
    assert_eq!(fixture.invalidation.call_count(), 1);
}

#[tokio::test]
async fn block_cache_failure_after_write() {
    let target = token(KEY_HASH, None);
    let fixture = Fixture::new(vec![Some(target)]).with_invalidation(FakeInvalidation::failing());
    *fixture.store.updated.lock().expect("a lock") = Some(token(KEY_HASH, None));
    let admin = caller("admin", Some("proxy_admin"), "hash-admin");
    let outcome = fixture
        .set(
            &request(KEY_HASH, "/key/block", true),
            &admin,
            &team_caller("admin", Some("proxy_admin")),
        )
        .await
        .expect("a cache failure never undoes the row");
    assert!(outcome.is_some());
    assert_eq!(fixture.store.update_count(), 1);
    assert_eq!(fixture.invalidation.call_count(), 1);
}

#[tokio::test]
async fn unblock_key_format_boundaries() {
    let fixture = Fixture::new(Vec::new());
    let admin = caller("admin", Some("proxy_admin"), "hash-admin");
    let error = fixture
        .set(
            &request("sk-", "/key/unblock", false),
            &admin,
            &team_caller("admin", Some("proxy_admin")),
        )
        .await
        .expect_err("an empty sk- body is an invalid key");
    assert_proxy(
        &error,
        "400",
        "bad_request_error",
        "key",
        "Invalid key format.",
    );
    assert_eq!(fixture.store.find_count(), 0);
}

#[tokio::test]
async fn unblock_hash_case_preserved() {
    let uppercase = "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789";
    let fixture = Fixture::new(vec![Some(token(uppercase, None))]);
    let admin = caller("admin", Some("proxy_admin"), "hash-admin");
    fixture
        .set(
            &request(uppercase, "/key/unblock", false),
            &admin,
            &team_caller("admin", Some("proxy_admin")),
        )
        .await
        .expect("the supplied hash is used as given");
    assert_eq!(
        fixture.store.find_calls.lock().expect("a lock")[0],
        uppercase
    );
}

#[tokio::test]
async fn access_check_admits_proxy_admin_before_the_read() {
    let store = ScriptedStore::new(Vec::new());
    let teams = FakeTeams::new(Vec::new());
    let admin = caller("admin", Some("proxy_admin"), "hash-admin");
    let deps = super::super::access::AccessDependencies {
        store: &store,
        teams: &teams,
        org_roles: org_roles(Vec::new()),
    };
    check_key_admin_access(
        &admin,
        &team_caller("admin", Some("proxy_admin")),
        "hash",
        "/key/block",
        &deps,
    )
    .await
    .expect("the proxy admin is admitted");
    assert_eq!(store.find_count(), 0);
}
