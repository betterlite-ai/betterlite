#![cfg(test)]
mod postgres;

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;
use betterlite_auth::auth_key_lookup::jwt::{
    JwtError, JwtMappingSource, jwt_key_mapping_cache_key,
};
use betterlite_auth::auth_read::jwt_rows::{JwtMappingFilter, JwtMappingRow};
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::hash::{hash_token, hash_token_if_needed};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Serialize, de::DeserializeOwned};

use super::caller::{DeleteCaller, INTERNAL_JOBS_API_KEY};
use super::error::KeyDeleteError;
use super::ports::{KeyDeleteTables, KeyGroupSync, KeyInvalidation};
use super::response::DeletedKeys;
use super::service::KeyDeleteService;
use crate::access_group_sync::key::KeySyncError;
use crate::key_archive::KeyArchiveError;
use crate::proxy_request_contracts::key::KeyRequest;

#[derive(Default)]
struct Journal {
    events: Vec<&'static str>,
    archived: Vec<String>,
    archived_changed_by: Option<String>,
    deleted_batches: Vec<Vec<String>>,
    deleted_each: Vec<Option<String>>,
    jwt_tokens: Vec<Vec<String>>,
    evicted: Vec<String>,
    jwt_evictions: Vec<Vec<String>>,
    group_syncs: Vec<(String, Vec<String>)>,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Fault {
    #[default]
    None,
    Archive,
    Delete,
    NullDelete,
    Evict,
    Groups,
}

#[derive(Default)]
struct Fake {
    found: Vec<LiteLLMVerificationToken>,
    by_alias: Vec<LiteLLMVerificationToken>,
    teams: BTreeMap<String, LiteLLMTeamTable>,
    mappings: Vec<JwtMappingRow>,
    no_database: bool,
    fault: Fault,
    journal: Mutex<Journal>,
}

impl Fake {
    fn new() -> Self {
        Self {
            found: Vec::new(),
            by_alias: Vec::new(),
            teams: BTreeMap::new(),
            mappings: Vec::new(),
            no_database: false,
            fault: Fault::None,
            journal: Mutex::new(Journal::default()),
        }
    }

    fn journal(&self) -> MutexGuard<'_, Journal> {
        self.journal.lock().expect("the journal lock")
    }

    fn record(&self, event: &'static str) {
        self.journal().events.push(event);
    }
}

#[async_trait]
impl KeyDeleteTables for Fake {
    async fn find_by_tokens(
        &self,
        hashed_tokens: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, KeyDeleteError> {
        assert!(!hashed_tokens.is_empty());
        if self.no_database {
            return Err(KeyDeleteError::NoDatabase);
        }
        self.record("find");
        Ok(self.found.clone())
    }

    async fn find_by_aliases(
        &self,
        key_aliases: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, KeyDeleteError> {
        assert!(!key_aliases.is_empty());
        self.record("aliases");
        Ok(self.by_alias.clone())
    }

    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, KeyDeleteError> {
        self.record("team");
        Ok(self.teams.get(team_id).cloned())
    }

    async fn archive(
        &self,
        rows: &[LiteLLMVerificationToken],
        _caller: &DeleteCaller,
        litellm_changed_by: Option<&str>,
    ) -> Result<(), KeyDeleteError> {
        if self.fault == Fault::Archive {
            return Err(KeyDeleteError::Archive(KeyArchiveError::InvalidTimestamp {
                column: "deleted_at",
            }));
        }
        let mut journal = self.journal();
        journal.events.push("archive");
        journal.archived = tokens(rows);
        journal.archived_changed_by = litellm_changed_by.map(str::to_owned);
        drop(journal);
        Ok(())
    }

    async fn delete_tokens(&self, hashed_tokens: &[String]) -> Result<Option<u64>, KeyDeleteError> {
        if self.fault == Fault::Delete {
            return Err(KeyDeleteError::Database(DbError::NoDbConnected));
        }
        if self.fault == Fault::NullDelete {
            return Ok(None);
        }
        let mut journal = self.journal();
        journal.events.push("delete");
        journal.deleted_batches.push(hashed_tokens.to_vec());
        drop(journal);
        let deleted = u64::try_from(self.found.len()).expect("a row count");
        Ok(Some(deleted))
    }

    async fn delete_token(&self, hashed_token: Option<&str>) -> Result<(), KeyDeleteError> {
        self.journal()
            .deleted_each
            .push(hashed_token.map(str::to_owned));
        if self.fault == Fault::Delete {
            return Err(KeyDeleteError::Database(DbError::NoDbConnected));
        }
        self.record("delete");
        Ok(())
    }
}

#[async_trait]
impl KeyInvalidation for Fake {
    async fn evict_jwt_mappings(&self, cache_keys: &[String]) -> Result<(), KeyDeleteError> {
        if self.fault == Fault::Evict {
            return Err(KeyDeleteError::Database(DbError::NoDbConnected));
        }
        let mut journal = self.journal();
        journal.events.push("evict");
        journal.jwt_evictions.push(cache_keys.to_vec());
        drop(journal);
        Ok(())
    }

    async fn delete_key_object(&self, hashed_token: &str) -> Result<(), KeyDeleteError> {
        let mut journal = self.journal();
        journal.events.push("evict-key");
        journal.evicted.push(hashed_token.to_owned());
        drop(journal);
        Ok(())
    }
}

#[async_trait]
impl KeyGroupSync for Fake {
    async fn detach(
        &self,
        key_token: &str,
        previous_access_group_ids: &[String],
    ) -> Result<(), KeyDeleteError> {
        if self.fault == Fault::Groups {
            return Err(KeyDeleteError::GroupSync(KeySyncError::Database(
                DbError::NoDbConnected,
            )));
        }
        let mut journal = self.journal();
        journal.events.push("groups");
        journal
            .group_syncs
            .push((key_token.to_owned(), previous_access_group_ids.to_vec()));
        drop(journal);
        Ok(())
    }
}

#[async_trait]
impl JwtMappingSource for Fake {
    async fn find_active_mapping(
        &self,
        _filter: &JwtMappingFilter,
    ) -> Result<Option<JwtMappingRow>, JwtError> {
        Ok(None)
    }

    async fn mappings_for_tokens(
        &self,
        hashed_tokens: &[String],
    ) -> Result<Vec<JwtMappingRow>, JwtError> {
        self.record("jwt");
        self.journal().jwt_tokens.push(hashed_tokens.to_vec());
        Ok(self.mappings.clone())
    }
}

fn service(fake: &Fake) -> KeyDeleteService<'_> {
    KeyDeleteService {
        tables: fake,
        jwt: fake,
        invalidation: fake,
        groups: fake,
    }
}

fn admin() -> DeleteCaller {
    DeleteCaller {
        user_id: Some("admin".to_owned()),
        user_role: Some(UserRole::ProxyAdmin),
        token: None,
        api_key: None,
        metadata: None,
        team_metadata: None,
    }
}

fn user(user_id: &str) -> DeleteCaller {
    DeleteCaller {
        user_id: Some(user_id.to_owned()),
        user_role: None,
        token: None,
        api_key: None,
        metadata: None,
        team_metadata: None,
    }
}

fn internal_job() -> DeleteCaller {
    DeleteCaller {
        user_id: None,
        user_role: None,
        token: None,
        api_key: Some(SecretString::from(INTERNAL_JOBS_API_KEY)),
        metadata: None,
        team_metadata: None,
    }
}

fn keys(tokens: &[&str]) -> KeyRequest {
    KeyRequest {
        keys: Some(tokens.iter().map(|token| (*token).to_owned()).collect()),
        key_aliases: None,
    }
}

fn aliases(names: &[&str]) -> KeyRequest {
    KeyRequest {
        keys: None,
        key_aliases: Some(names.iter().map(|name| (*name).to_owned()).collect()),
    }
}

fn position(events: &[&'static str], wanted: &str) -> usize {
    events
        .iter()
        .position(|event| *event == wanted)
        .unwrap_or_else(|| panic!("{wanted} is missing from the journal"))
}

fn hashed(token: &str) -> String {
    hash_token_if_needed(token)
}

fn tokens(rows: &[LiteLLMVerificationToken]) -> Vec<String> {
    rows.iter()
        .filter_map(|row| {
            row.token
                .as_ref()
                .map(|token| token.expose_secret().to_owned())
        })
        .collect()
}

#[derive(Serialize)]
struct RowJson<'row> {
    token: &'row str,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_id: Option<&'row str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    team_id: Option<&'row str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access_group_ids: Option<Vec<&'row str>>,
}

fn row(
    token: &str,
    user_id: Option<&str>,
    team_id: Option<&str>,
    groups: Option<&[&str]>,
) -> LiteLLMVerificationToken {
    // the stored row keeps the hash, never the key the caller typed
    let stored = hashed(token);
    from_json(RowJson {
        token: &stored,
        user_id,
        team_id,
        access_group_ids: groups.map(<[&str]>::to_vec),
    })
}

#[derive(Serialize)]
struct MemberJson<'row> {
    user_id: Option<&'row str>,
    role: &'row str,
}

#[derive(Serialize)]
struct TeamJson<'row> {
    team_id: &'row str,
    members_with_roles: Vec<MemberJson<'row>>,
}

fn team(team_id: &str, members: &[(Option<&str>, &str)]) -> LiteLLMTeamTable {
    from_json(TeamJson {
        team_id,
        members_with_roles: members
            .iter()
            .map(|(user_id, role)| MemberJson {
                user_id: *user_id,
                role,
            })
            .collect(),
    })
}

fn from_json<T, Source>(source: Source) -> T
where
    T: DeserializeOwned,
    Source: Serialize,
{
    let value = serde_json::to_value(source).expect("a serializable fixture");
    serde_json::from_value(value).expect("a decodable fixture")
}

#[tokio::test]
async fn delete_keys_precede_aliases() {
    let fake = Fake {
        found: vec![row("sk-a", Some("u"), None, None)],
        by_alias: vec![row("sk-b", Some("u"), None, None)],
        ..Fake::new()
    };
    let outcome = service(&fake)
        .delete(
            &KeyRequest {
                keys: Some(vec!["sk-a".to_owned()]),
                key_aliases: Some(vec!["alias-b".to_owned()]),
            },
            &admin(),
            None,
        )
        .await
        .expect("the delete succeeds");
    let journal = fake.journal();
    assert_eq!(outcome.echo, vec!["sk-a".to_owned()]);
    assert_eq!(journal.deleted_batches, vec![vec![hashed("sk-a")]]);
    assert!(!journal.events.contains(&"aliases"));
    drop(journal);
}

#[tokio::test]
async fn delete_empty_lists_422() {
    let both_empty = serde_json::from_str::<JsonValue>(r#"{"keys": [], "key_aliases": []}"#)
        .expect("the empty-list request parses");
    let error = KeyRequest::from_value(&both_empty).expect_err("two empty lists are refused");
    assert_eq!(
        error.to_string(),
        "At least one of 'keys' or 'key_aliases' must be provided."
    );
    let missing = serde_json::from_str::<JsonValue>("{}").expect("the missing-list request parses");
    KeyRequest::from_value(&missing).expect_err("a missing list pair is refused");
}

#[tokio::test]
async fn delete_partial_missing_echo() {
    let fake = Fake {
        found: vec![row("sk-a", Some("u"), None, None)],
        ..Fake::new()
    };
    let outcome = service(&fake)
        .delete(&keys(&["sk-a", "sk-b"]), &admin(), None)
        .await
        .expect("the request succeeds");
    assert_eq!(outcome.echo, vec!["sk-a".to_owned(), "sk-b".to_owned()]);
    assert_eq!(
        outcome.response.failed_tokens,
        vec![hashed("sk-a"), hashed("sk-b")]
    );
    assert_eq!(
        outcome.response.deleted_keys,
        DeletedKeys::Count { deleted_keys: 1 }
    );
}

#[tokio::test]
async fn delete_duplicates_echo() {
    let fake = Fake {
        found: vec![row("sk-a", Some("u"), None, None)],
        ..Fake::new()
    };
    let outcome = service(&fake)
        .delete(&keys(&["sk-a", "sk-a"]), &admin(), None)
        .await
        .expect("the request succeeds");
    assert_eq!(outcome.echo, vec!["sk-a".to_owned(), "sk-a".to_owned()]);
    assert_eq!(
        outcome.response.failed_tokens,
        vec![hashed("sk-a"), hashed("sk-a")]
    );
}

#[tokio::test]
async fn delete_aliases_echo() {
    let fake = Fake {
        by_alias: vec![row("sk-a", Some("u"), None, None)],
        found: vec![row("sk-a", Some("u"), None, None)],
        ..Fake::new()
    };
    let outcome = service(&fake)
        .delete(&aliases(&["first", "second"]), &admin(), None)
        .await
        .expect("the request succeeds");
    assert_eq!(outcome.echo, vec!["first".to_owned(), "second".to_owned()]);
    assert_eq!(fake.journal().deleted_batches, vec![vec![hashed("sk-a")]]);
    assert!(outcome.response.failed_tokens.is_empty());
}

#[tokio::test]
async fn delete_changed_by() {
    let fake = Fake {
        found: vec![row("sk-a", Some("u"), None, None)],
        ..Fake::new()
    };
    service(&fake)
        .delete(&keys(&["sk-a"]), &admin(), Some("actor"))
        .await
        .expect("the request succeeds");
    assert_eq!(fake.journal().archived_changed_by, Some("actor".to_owned()));
}

#[tokio::test]
async fn delete_caller_identity_and_event_caller() {
    let caller = DeleteCaller {
        user_id: Some("actor".to_owned()),
        user_role: None,
        token: Some(SecretString::from("sk-token")),
        api_key: Some(SecretString::from("sk-api")),
        metadata: Some(
            serde_json::from_str::<JsonValue>(r#"{"source": "test"}"#)
                .expect("the caller metadata parses"),
        ),
        team_metadata: None,
    };
    let identity = caller.identity();
    assert_eq!(identity.user_id.as_deref(), Some("actor"));
    assert!(identity.api_key.is_some());
    let event = caller.key_event_caller();
    assert_eq!(event.identity.user_id.as_deref(), Some("actor"));
    assert!(event.token.is_some());
}

#[tokio::test]
async fn delete_owner_partial_missing() {
    let fake = Fake {
        found: vec![
            row("sk-a", Some("owner"), None, None),
            row("sk-b", Some("owner"), None, None),
        ],
        ..Fake::new()
    };
    let outcome = service(&fake)
        .delete(&keys(&["sk-a", "sk-b", "sk-missing"]), &user("owner"), None)
        .await
        .expect("the owned rows are deleted");
    assert_eq!(
        outcome.response.deleted_keys,
        DeletedKeys::Tokens(vec![Some(hashed("sk-a")), Some(hashed("sk-b"))])
    );
    assert_eq!(outcome.response.failed_tokens, vec![hashed("sk-missing")]);
}

#[tokio::test]
async fn delete_proxy_admin() {
    let fake = Fake {
        found: vec![row("sk-a", Some("owner"), Some("team-a"), None)],
        ..Fake::new()
    };
    let outcome = service(&fake)
        .delete(&keys(&["sk-a"]), &admin(), None)
        .await
        .expect("a proxy admin deletes any key");
    assert_eq!(outcome.rows.len(), 1);
    assert!(!fake.journal().events.contains(&"team"));
}

#[tokio::test]
async fn delete_internal_job() {
    let fake = Fake {
        found: vec![row("sk-a", Some("owner"), Some("team-a"), None)],
        ..Fake::new()
    };
    service(&fake)
        .delete(&keys(&["sk-a"]), &internal_job(), None)
        .await
        .expect("the internal jobs account deletes any key");
    assert!(!fake.journal().events.contains(&"team"));
}

#[tokio::test]
async fn delete_team_admin() {
    let fake = Fake {
        found: vec![row("sk-a", Some("owner"), Some("team-a"), None)],
        teams: BTreeMap::from([(
            "team-a".to_owned(),
            team("team-a", &[(Some("leader"), "admin")]),
        )]),
        ..Fake::new()
    };
    service(&fake)
        .delete(&keys(&["sk-a"]), &user("leader"), None)
        .await
        .expect("a team admin deletes a team key");
}

#[tokio::test]
async fn delete_owner() {
    let fake = Fake {
        found: vec![row("sk-a", Some("leader"), Some("team-a"), None)],
        teams: BTreeMap::from([(
            "team-a".to_owned(),
            team("team-a", &[(Some("leader"), "user")]),
        )]),
        ..Fake::new()
    };
    service(&fake)
        .delete(&keys(&["sk-a"]), &user("leader"), None)
        .await
        .expect("the key owner deletes the key");
}

#[tokio::test]
async fn delete_null_owner_denied() {
    let fake = Fake {
        found: vec![row("sk-a", None, None, None)],
        ..Fake::new()
    };
    let error = service(&fake)
        .delete(&keys(&["sk-a"]), &user("someone"), None)
        .await
        .expect_err("a key without an owner is never owned");
    assert_eq!(error.status_code(), 403);
    assert!(fake.journal().archived.is_empty());
}

#[tokio::test]
async fn delete_missing_team_denied() {
    let fake = Fake {
        found: vec![row("sk-a", Some("owner"), Some("team-a"), None)],
        ..Fake::new()
    };
    let error = service(&fake)
        .delete(&keys(&["sk-a"]), &user("owner"), None)
        .await
        .expect_err("a missing team denies even the owner");
    assert_eq!(error.status_code(), 403);
    assert!(fake.journal().archived.is_empty());
}

#[tokio::test]
async fn delete_foreign_aborts_all() {
    let fake = Fake {
        found: vec![
            row("sk-a", Some("owner"), None, None),
            row("sk-b", Some("foreign"), None, None),
        ],
        ..Fake::new()
    };
    let error = service(&fake)
        .delete(&keys(&["sk-a", "sk-b"]), &user("owner"), None)
        .await
        .expect_err("one foreign key aborts the whole request");
    assert_eq!(error.status_code(), 403);
    let journal = fake.journal();
    assert!(journal.archived.is_empty());
    assert!(journal.deleted_batches.is_empty());
    drop(journal);
}

#[tokio::test]
async fn delete_jwt_snapshot_before_cascade() {
    let fake = Fake {
        found: vec![row("sk-a", Some("u"), None, None)],
        mappings: vec![JwtMappingRow {
            token: hashed("sk-a"),
            jwt_issuer: "issuer".to_owned(),
            jwt_claim_name: "sub".to_owned(),
            jwt_claim_value: "claim".to_owned(),
        }],
        ..Fake::new()
    };
    service(&fake)
        .delete(&keys(&["sk-a"]), &admin(), None)
        .await
        .expect("the request succeeds");
    let journal = fake.journal();
    assert!(position(&journal.events, "jwt") < position(&journal.events, "delete"));
    assert_eq!(journal.jwt_tokens, vec![vec![hashed("sk-a")]]);
    assert_eq!(
        journal.jwt_evictions,
        vec![vec![jwt_key_mapping_cache_key(
            "sub",
            "claim",
            Some("issuer")
        )]]
    );
}

#[tokio::test]
async fn delete_admin_and_owner_results() {
    let admin_fake = Fake {
        found: vec![
            row("sk-a", Some("owner"), None, None),
            row("sk-b", Some("owner"), None, None),
        ],
        ..Fake::new()
    };
    let admin_outcome = service(&admin_fake)
        .delete(&keys(&["sk-a", "sk-b"]), &admin(), None)
        .await
        .expect("the admin request succeeds");
    assert_eq!(
        admin_outcome.response.deleted_keys,
        DeletedKeys::Count { deleted_keys: 2 }
    );
    assert_eq!(
        admin_outcome.response.failed_tokens,
        vec![hashed("sk-a"), hashed("sk-b")]
    );
    let owner_fake = Fake {
        found: vec![row("sk-a", Some("owner"), None, None)],
        ..Fake::new()
    };
    let owner_outcome = service(&owner_fake)
        .delete(&keys(&["sk-a"]), &user("owner"), None)
        .await
        .expect("the owner request succeeds");
    assert_eq!(
        owner_outcome.response.deleted_keys,
        DeletedKeys::Tokens(vec![Some(hashed("sk-a"))])
    );
    assert!(owner_outcome.response.failed_tokens.is_empty());
}

#[tokio::test]
async fn delete_hash_and_double_hash_eviction() {
    let fake = Fake {
        found: vec![row("sk-a", Some("owner"), None, None)],
        ..Fake::new()
    };
    service(&fake)
        .delete(&keys(&["sk-a"]), &user("owner"), None)
        .await
        .expect("the owner request succeeds");
    let normalized = hashed("sk-a");
    assert_eq!(
        fake.journal().evicted,
        vec![normalized.clone(), hash_token(&normalized)]
    );
}

#[tokio::test]
async fn delete_access_groups_last() {
    let fake = Fake {
        found: vec![row("sk-a", Some("owner"), None, Some(&["group-a"]))],
        ..Fake::new()
    };
    service(&fake)
        .delete(&keys(&["sk-a"]), &user("owner"), None)
        .await
        .expect("the owner request succeeds");
    let journal = fake.journal();
    assert_eq!(*journal.events.last().expect("an event"), "groups");
    assert_eq!(
        journal.group_syncs,
        vec![(hashed("sk-a"), vec!["group-a".to_owned()])]
    );
}

#[tokio::test]
async fn archive_failure_keeps_live_keys() {
    let fake = Fake {
        found: vec![row("sk-a", Some("u"), None, None)],
        fault: Fault::Archive,
        ..Fake::new()
    };
    service(&fake)
        .delete(&keys(&["sk-a"]), &admin(), None)
        .await
        .expect_err("the archive failure reaches the caller");
    let journal = fake.journal();
    assert!(journal.deleted_batches.is_empty());
    assert!(!journal.events.contains(&"jwt"));
    drop(journal);
}

#[tokio::test]
async fn delete_failure_retains_archive() {
    let fake = Fake {
        found: vec![row("sk-a", Some("u"), None, None)],
        fault: Fault::Delete,
        ..Fake::new()
    };
    service(&fake)
        .delete(&keys(&["sk-a"]), &admin(), None)
        .await
        .expect_err("the delete failure reaches the caller");
    let journal = fake.journal();
    assert_eq!(journal.archived, vec![hashed("sk-a")]);
    assert!(journal.evicted.is_empty());
    drop(journal);
}

#[tokio::test]
async fn mapping_eviction_failure_keeps_delete() {
    let fake = Fake {
        found: vec![row("sk-a", Some("u"), None, Some(&["group-a"]))],
        fault: Fault::Evict,
        ..Fake::new()
    };
    service(&fake)
        .delete(&keys(&["sk-a"]), &admin(), None)
        .await
        .expect_err("the eviction failure reaches the caller");
    let journal = fake.journal();
    assert_eq!(journal.deleted_batches, vec![vec![hashed("sk-a")]]);
    assert!(journal.group_syncs.is_empty());
    assert!(!journal.events.contains(&"evict-key"));
    drop(journal);
}

#[tokio::test]
async fn group_sync_failure_keeps_delete() {
    let fake = Fake {
        found: vec![row("sk-a", Some("u"), None, Some(&["group-a"]))],
        fault: Fault::Groups,
        ..Fake::new()
    };
    service(&fake)
        .delete(&keys(&["sk-a"]), &admin(), None)
        .await
        .expect_err("the group sync failure reaches the caller");
    let journal = fake.journal();
    assert_eq!(journal.deleted_batches, vec![vec![hashed("sk-a")]]);
    assert_eq!(
        journal.evicted,
        vec![hashed("sk-a"), hash_token(&hashed("sk-a"))]
    );
}

#[tokio::test]
async fn delete_owner_failure_attempts_every_row() {
    let fake = Fake {
        found: vec![
            row("sk-a", Some("owner"), None, None),
            row("sk-b", Some("owner"), None, None),
        ],
        fault: Fault::Delete,
        ..Fake::new()
    };
    let error = service(&fake)
        .delete(&keys(&["sk-a", "sk-b"]), &user("owner"), None)
        .await
        .expect_err("the first failing row reaches the caller");
    assert!(matches!(error, KeyDeleteError::Database(_)));
    assert_eq!(
        fake.journal().deleted_each,
        vec![Some(hashed("sk-a")), Some(hashed("sk-b"))]
    );
}

#[tokio::test]
async fn delete_no_database() {
    let fake = Fake {
        no_database: true,
        ..Fake::new()
    };
    let error = service(&fake)
        .delete(&keys(&["sk-a"]), &admin(), None)
        .await
        .expect_err("no database fails the request");
    assert!(matches!(error, KeyDeleteError::NoDatabase));
    assert_eq!(error.status_code(), 500);
    assert_eq!(error.detail(), "Not connected to DB!");
}

#[tokio::test]
async fn delete_missing_all() {
    let fake = Fake::default();
    let error = service(&fake)
        .delete(&keys(&["sk-a"]), &admin(), None)
        .await
        .expect_err("a wholly missing set is a 404");
    assert!(matches!(error, KeyDeleteError::NoKeysFound));
    assert_eq!(error.status_code(), 404);
    assert!(fake.journal().archived.is_empty());
}

#[tokio::test]
async fn delete_denied_error_shape() {
    let fake = Fake {
        found: vec![row("sk-a", Some("foreign"), None, None)],
        ..Fake::new()
    };
    let error = service(&fake)
        .delete(&keys(&["sk-a"]), &user("owner"), None)
        .await
        .expect_err("the foreign key is denied");
    assert!(matches!(error, KeyDeleteError::NotAuthorized));
    assert_eq!(error.status_code(), 403);
    assert_eq!(error.detail(), "You are not authorized to delete this key");
}

#[tokio::test]
async fn delete_null_result() {
    let fake = Fake {
        found: vec![row("sk-a", Some("u"), None, None)],
        fault: Fault::NullDelete,
        ..Fake::new()
    };
    let error = service(&fake)
        .delete(&keys(&["sk-a"]), &admin(), None)
        .await
        .expect_err("a null delete result fails the request");
    assert!(matches!(error, KeyDeleteError::NullDeleteResult));
    assert_eq!(error.status_code(), 500);
    assert_eq!(fake.journal().archived, vec![hashed("sk-a")]);
}

#[tokio::test]
async fn postgres_pinned_rows() {
    Box::pin(postgres::postgres_pinned_rows()).await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    Box::pin(postgres::postgres_failure_effects()).await;
}

#[tokio::test]
async fn postgres_alias_rows() {
    Box::pin(postgres::postgres_alias_rows()).await;
}

#[tokio::test]
async fn postgres_archive_precedes_delete() {
    Box::pin(postgres::postgres_archive_precedes_delete()).await;
}

#[tokio::test]
async fn postgres_team_admin_delete() {
    Box::pin(postgres::postgres_team_admin_delete()).await;
}
