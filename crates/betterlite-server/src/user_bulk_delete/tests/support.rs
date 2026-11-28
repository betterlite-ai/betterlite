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
use serde_json::json;

use crate::audit_events::callbacks::AuditCallbackConfig;
use crate::audit_events::identity::CallerIdentity;
use crate::audit_events::record::AuditLogRecord;
use crate::audit_events::settings::AuditSettings;
use crate::audit_events::sink::AuditClock;
use crate::key_events::audit::{KeyAuditScheduler, KeyEventAudit};
use crate::key_events::types::KeyEventCaller;
use crate::user_bulk_delete::error::UserBatchError;
use crate::user_bulk_delete::fixtures::batch::{BatchFixture, fixture};
use crate::user_bulk_delete::fixtures::memory::{FailurePoint, MemorySeed, MemoryTeam};
use crate::user_bulk_delete::rows::{OrganizationGrant, TeamMembershipRow};
use crate::user_bulk_delete::service::ChangeContext;
use crate::user_contracts::bulk_delete::{BulkDeleteUserRequest, UserDeleteResult};

fn from_json<T, V>(value: V) -> T
where
    T: DeserializeOwned,
    V: Serialize,
{
    serde_json::from_value(serde_json::to_value(value).unwrap()).unwrap()
}

pub fn auth(fields: &[(&str, &str)]) -> UserAPIKeyAuth {
    let input: BTreeMap<String, JsonData> = fields
        .iter()
        .map(|(name, value)| ((*name).to_owned(), JsonData::String((*value).to_owned())))
        .collect();
    UserAPIKeyAuth::construct(AuthInput::Dict(input)).unwrap()
}

pub fn proxy_admin() -> UserAPIKeyAuth {
    auth(&[
        ("user_id", "admin"),
        ("user_role", "proxy_admin"),
        ("token", "sk-admin"),
    ])
}

pub fn request(ids: &[&str]) -> BulkDeleteUserRequest {
    BulkDeleteUserRequest {
        user_ids: ids.iter().map(|id| (*id).to_owned()).collect(),
    }
}

pub fn change<'change>(
    admin_name: Option<&'change str>,
    changed_by: Option<&'change str>,
) -> ChangeContext<'change> {
    ChangeContext {
        admin_name,
        changed_by,
    }
}

pub fn user(user_id: &str, user_email: Option<&str>, teams: &[&str]) -> LiteLLMUserTable {
    from_json(json!({
        "user_id": user_id,
        "user_email": user_email,
        "teams": teams,
    }))
}

pub fn member(user_id: &str) -> Member {
    from_json(json!({ "user_id": user_id, "role": "user" }))
}

pub fn team(team_id: &str, members: &[&str]) -> MemoryTeam {
    MemoryTeam {
        team_id: team_id.to_owned(),
        members: members.iter().map(|member_id| member(member_id)).collect(),
    }
}

pub fn key(token: &str, user_id: &str, team_id: Option<&str>) -> LiteLLMVerificationToken {
    from_json(json!({
        "token": token,
        "user_id": user_id,
        "team_id": team_id,
    }))
}

pub fn grant(user_id: &str, organization_id: &str, user_role: &str) -> OrganizationGrant {
    OrganizationGrant {
        user_id: Some(user_id.to_owned()),
        organization_id: Some(organization_id.to_owned()),
        user_role: Some(user_role.to_owned()),
    }
}

pub fn membership(user_id: &str, team_id: &str) -> TeamMembershipRow {
    TeamMembershipRow {
        user_id: Some(user_id.to_owned()),
        team_id: Some(team_id.to_owned()),
    }
}

pub fn jwt_mapping(token: &str, claim_name: &str, claim_value: &str) -> JwtMappingRow {
    JwtMappingRow {
        token: token.to_owned(),
        jwt_issuer: "https://issuer.example".to_owned(),
        jwt_claim_name: claim_name.to_owned(),
        jwt_claim_value: claim_value.to_owned(),
    }
}

pub fn fixture_with(seed: MemorySeed) -> BatchFixture {
    fixture(seed, BTreeSet::new(), None)
}

pub fn failing(seed: MemorySeed, failures: &[FailurePoint]) -> BatchFixture {
    fixture(seed, failures.iter().copied().collect(), None)
}

pub async fn delete(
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

pub fn events(fixture: &BatchFixture) -> Vec<String> {
    fixture.effects.events()
}

pub fn matching(events: &[String], prefix: &str) -> Vec<String> {
    events
        .iter()
        .filter(|event| event.starts_with(prefix))
        .cloned()
        .collect()
}

pub fn position(events: &[String], entry: &str) -> usize {
    events
        .iter()
        .position(|event| event == entry)
        .unwrap_or_else(|| panic!("{entry} is missing from {events:?}"))
}

pub fn problem(error: UserBatchError) -> (u16, String) {
    match error {
        UserBatchError::Problem(problem) => (problem.0.status, problem.0.detail),
        other => panic!("expected a problem, got {other}"),
    }
}

pub fn details(results: &[UserDeleteResult]) -> Vec<Option<String>> {
    results.iter().map(|result| result.error.clone()).collect()
}

pub fn emails(results: &[UserDeleteResult]) -> Vec<Option<String>> {
    results
        .iter()
        .map(|result| result.user_email.clone())
        .collect()
}

pub fn teams_removed(results: &[UserDeleteResult]) -> Vec<Vec<String>> {
    results
        .iter()
        .map(|result| result.teams_removed.clone())
        .collect()
}

pub fn successes(results: &[UserDeleteResult]) -> Vec<bool> {
    results.iter().map(|result| result.success).collect()
}

pub fn user_with_permission(user_id: &str) -> LiteLLMUserTable {
    from_json(json!({
        "user_id": user_id,
        "object_permission": {
            "object_permission_id": "perm-1",
            "mcp_access_groups": ["group-a"],
            "mcp_tool_permissions": {"server-a": ["tool-a"]},
        },
    }))
}

#[derive(Default)]
pub struct RecordingKeyScheduler {
    records: Mutex<Vec<AuditLogRecord>>,
}

impl RecordingKeyScheduler {
    pub fn records(&self) -> Vec<AuditLogRecord> {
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

pub struct EnabledAuditSettings;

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

pub struct FixedAuditClock;

impl AuditClock for FixedAuditClock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-01-02T03:04:05+00:00").unwrap()
    }
}

pub fn key_audit(scheduler: Arc<RecordingKeyScheduler>) -> KeyEventAudit {
    let sink: Arc<dyn KeyAuditScheduler> = scheduler;
    KeyEventAudit {
        settings: Arc::new(EnabledAuditSettings),
        clock: Arc::new(FixedAuditClock),
        new_id: Arc::new(|| "audit-1".to_owned()),
        scheduler: sink,
        litellm_proxy_admin_name: None,
    }
}

pub fn key_event_caller() -> KeyEventCaller {
    KeyEventCaller {
        identity: CallerIdentity {
            user_id: Some("admin".to_owned()),
            api_key: Some(SecretString::from("sk-admin")),
            metadata: None,
            team_metadata: None,
        },
        token: Some(SecretString::from("sk-admin")),
    }
}
