use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_read::jwt_rows::JwtMappingRow;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::member::Member;
use chrono::{DateTime, FixedOffset};
use secrecy::SecretString;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::key_events::audit::{KeyAuditScheduler, KeyEventAudit};
use crate::key_events::types::KeyEventCaller;
use crate::user_bulk_delete::error::UserBatchError;
use crate::user_bulk_delete::fixtures::batch::{BatchFixture, fixture};
use crate::user_bulk_delete::fixtures::memory::{FailurePoint, MemorySeed, MemoryTeam};
use crate::user_bulk_delete::rows::{OrganizationGrant, TeamMembershipRow};
use crate::user_bulk_delete::service::ChangeContext;
use crate::user_contracts::bulk_delete::{BulkDeleteUserRequest, UserDeleteResult};
use betterlite_server_base::audit_events::callbacks::AuditCallbackConfig;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::AuditSettings;
use betterlite_server_base::audit_events::sink::AuditClock;

fn from_json<T, V>(value: V) -> T
where
    T: DeserializeOwned,
    V: Serialize,
{
    serde_json::from_value(serde_json::to_value(value).unwrap()).unwrap()
}

pub(super) fn auth(fields: &[(&str, &str)]) -> UserAPIKeyAuth {
    let input: BTreeMap<String, JsonData> = fields
        .iter()
        .map(|(name, value)| ((*name).to_owned(), JsonData::String((*value).to_owned())))
        .collect();
    UserAPIKeyAuth::construct(AuthInput::Dict(input)).unwrap()
}

pub(super) fn proxy_admin() -> UserAPIKeyAuth {
    auth(&[
        ("user_id", "admin"),
        ("user_role", "proxy_admin"),
        ("token", "sk-admin"),
    ])
}

pub(super) fn request(ids: &[&str]) -> BulkDeleteUserRequest {
    BulkDeleteUserRequest {
        user_ids: ids.iter().map(|id| (*id).to_owned()).collect(),
    }
}

pub(super) fn change<'change>(
    admin_name: Option<&'change str>,
    changed_by: Option<&'change str>,
) -> ChangeContext<'change> {
    ChangeContext {
        admin_name,
        changed_by,
    }
}

#[derive(Serialize)]
struct UserFields<'user> {
    user_id: &'user str,
    user_email: Option<&'user str>,
    teams: &'user [&'user str],
}

pub(super) fn user(user_id: &str, user_email: Option<&str>, teams: &[&str]) -> LiteLLMUserTable {
    from_json(UserFields {
        user_id,
        user_email,
        teams,
    })
}

#[derive(Serialize)]
struct MemberFields<'member> {
    user_id: &'member str,
    role: &'member str,
}

pub(super) fn member(user_id: &str) -> Member {
    from_json(MemberFields {
        user_id,
        role: "user",
    })
}

pub(super) fn team(team_id: &str, members: &[&str]) -> MemoryTeam {
    MemoryTeam {
        team_id: team_id.to_owned(),
        members: members.iter().map(|member_id| member(member_id)).collect(),
    }
}

#[derive(Serialize)]
struct KeyFields<'key> {
    token: &'key str,
    user_id: &'key str,
    team_id: Option<&'key str>,
}

pub(super) fn key(token: &str, user_id: &str, team_id: Option<&str>) -> LiteLLMVerificationToken {
    from_json(KeyFields {
        token,
        user_id,
        team_id,
    })
}

pub(super) fn grant(user_id: &str, organization_id: &str, user_role: &str) -> OrganizationGrant {
    OrganizationGrant {
        user_id: user_id.to_owned(),
        organization_id: organization_id.to_owned(),
        user_role: Some(user_role.to_owned()),
    }
}

pub(super) fn membership(user_id: &str, team_id: &str) -> TeamMembershipRow {
    TeamMembershipRow {
        user_id: user_id.to_owned(),
        team_id: team_id.to_owned(),
    }
}

pub(super) fn jwt_mapping(token: &str, claim_name: &str, claim_value: &str) -> JwtMappingRow {
    JwtMappingRow {
        token: token.to_owned(),
        jwt_issuer: "https://issuer.example".to_owned(),
        jwt_claim_name: claim_name.to_owned(),
        jwt_claim_value: claim_value.to_owned(),
    }
}

pub(super) fn fixture_with(seed: MemorySeed) -> BatchFixture {
    fixture(seed, BTreeSet::new(), None)
}

pub(super) fn failing(seed: MemorySeed, failures: &[FailurePoint]) -> BatchFixture {
    fixture(seed, failures.iter().copied().collect(), None)
}

pub(super) async fn delete(
    fixture: &BatchFixture,
    ids: &[&str],
    caller: &UserAPIKeyAuth,
    change: &ChangeContext<'_>,
) -> Result<Vec<UserDeleteResult>, UserBatchError> {
    fixture
        .service()
        .bulk_delete_users(&request(ids), caller, change)
        .await
}

pub(super) fn events(fixture: &BatchFixture) -> Vec<String> {
    fixture.effects.events()
}

pub(super) fn matching(events: &[String], prefix: &str) -> Vec<String> {
    events
        .iter()
        .filter(|event| event.starts_with(prefix))
        .cloned()
        .collect()
}

pub(super) fn position(events: &[String], entry: &str) -> usize {
    events
        .iter()
        .position(|event| event == entry)
        .unwrap_or_else(|| panic!("{entry} is missing from {events:?}"))
}

pub(super) fn problem(error: UserBatchError) -> (u16, String) {
    match error {
        UserBatchError::Problem(problem) => (problem.0.status, problem.0.detail),
        other @ (UserBatchError::Removal(_)
        | UserBatchError::Database(_)
        | UserBatchError::UserRecord(_)
        | UserBatchError::KeyRecord(_)
        | UserBatchError::Jwt(_)
        | UserBatchError::Archive(_)
        | UserBatchError::Invalidation(_)
        | UserBatchError::Audit(_)
        | UserBatchError::Encode(_)
        | UserBatchError::MissingRow) => panic!("expected a problem, got {other}"),
    }
}

pub(super) fn details(results: &[UserDeleteResult]) -> Vec<Option<String>> {
    results.iter().map(|result| result.error.clone()).collect()
}

pub(super) fn emails(results: &[UserDeleteResult]) -> Vec<Option<String>> {
    results
        .iter()
        .map(|result| result.user_email.clone())
        .collect()
}

pub(super) fn teams_removed(results: &[UserDeleteResult]) -> Vec<Vec<String>> {
    results
        .iter()
        .map(|result| result.teams_removed.clone())
        .collect()
}

pub(super) fn successes(results: &[UserDeleteResult]) -> Vec<bool> {
    results.iter().map(|result| result.success).collect()
}

#[derive(Serialize)]
struct PermissionFields<'permission> {
    object_permission_id: &'permission str,
    mcp_access_groups: &'permission [&'permission str],
    mcp_tool_permissions: BTreeMap<&'permission str, Vec<&'permission str>>,
}

#[derive(Serialize)]
struct UserWithPermissionFields<'user> {
    user_id: &'user str,
    object_permission: PermissionFields<'user>,
}

pub(super) fn user_with_permission(user_id: &str) -> LiteLLMUserTable {
    from_json(UserWithPermissionFields {
        user_id,
        object_permission: PermissionFields {
            object_permission_id: "perm-1",
            mcp_access_groups: &["group-a"],
            mcp_tool_permissions: BTreeMap::from([("server-a", vec!["tool-a"])]),
        },
    })
}

#[derive(Default)]
pub(super) struct RecordingKeyScheduler {
    records: Mutex<Vec<AuditLogRecord>>,
}

impl RecordingKeyScheduler {
    pub(super) fn records(&self) -> Vec<AuditLogRecord> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl KeyAuditScheduler for RecordingKeyScheduler {
    fn schedule(&self, record: AuditLogRecord) {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record);
    }
}

pub(super) struct EnabledAuditSettings;

impl AuditSettings for EnabledAuditSettings {
    fn is_audit_logging_enabled(&self, _explicit: Option<bool>) -> bool {
        true
    }

    fn audit_log_callbacks(&self) -> &[AuditCallbackConfig] {
        &[]
    }

    fn s3_audit_callback_params(&self) -> Option<&JsonValue> {
        None
    }
}

pub(super) struct FixedAuditClock;

impl AuditClock for FixedAuditClock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-01-02T03:04:05+00:00").unwrap()
    }
}

pub(super) fn key_audit(scheduler: Arc<RecordingKeyScheduler>) -> KeyEventAudit {
    let sink: Arc<dyn KeyAuditScheduler> = scheduler;
    KeyEventAudit {
        settings: Arc::new(EnabledAuditSettings),
        clock: Arc::new(FixedAuditClock),
        new_id: Arc::new(|| "audit-1".to_owned()),
        scheduler: sink,
        litellm_proxy_admin_name: None,
    }
}

pub(super) fn key_event_caller() -> KeyEventCaller {
    KeyEventCaller {
        identity: CallerIdentity {
            user_id: Some("admin".to_owned()),
            api_key: Some(SecretString::from("sk-admin")),
            // the changed-by header is honored only for a key whose metadata allows it
            metadata: Some(
                serde_json::from_str(r#"{"allow_litellm_changed_by_header": true}"#).unwrap(),
            ),
            team_metadata: None,
        },
        token: Some(SecretString::from("sk-admin")),
    }
}
