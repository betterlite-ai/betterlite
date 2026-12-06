use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::password_policy::Settings;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::json;

use super::fakes::{
    CALLER_TOKEN, FakeArchive, FakeBreach, FakeEviction, FakeHasher, FakePasswords, FakeRows,
    OTHER_TEAM, RecordingAudit, UI_TEAM, caller, caller_with_metadata, session_row,
};
use crate::proxy_request_contracts::user::{ChangePasswordRequest, ChangePasswordResponse};
use crate::ui_sessions::change::{
    ChangePasswordDeps, PASSWORD_CHANGED_AUDIT_VALUES, PASSWORD_CHANGED_MESSAGE, change_password,
};
use crate::ui_sessions::decode::decode_password_change_request;
use crate::ui_sessions::error::UiSessionError;
use crate::ui_sessions::ports::{
    SessionArchive, SessionEviction, UiSessionAudit, UiSessionRows, UserPasswords,
};
use crate::ui_sessions::revoke::Revocation;
use crate::ui_sessions::session_kind::CallerFields;

const CURRENT: &str = "Stored-Passw0rd!";
const NEW: &str = "Fresh-Passw0rd!";

struct World {
    passwords: FakePasswords,
    rows: FakeRows,
    archive: FakeArchive,
    eviction: FakeEviction,
    hasher: FakeHasher,
    breach: FakeBreach,
    audit: RecordingAudit,
    policy: Settings,
}

impl World {
    fn new() -> Self {
        Self {
            passwords: FakePasswords {
                stored: Some("stored-hash".to_owned()),
                // ast-grep-ignore: no-default-struct-update - the fixture names only the field this case reads
                ..FakePasswords::default()
            },
            rows: FakeRows::default(),
            archive: FakeArchive::default(),
            eviction: FakeEviction::default(),
            hasher: FakeHasher::default(),
            breach: FakeBreach::default(),
            audit: RecordingAudit::default(),
            policy: Settings::default(),
        }
    }

    fn deps(&self) -> ChangePasswordDeps<'_> {
        self.deps_with_database(true)
    }

    fn deps_without_db(&self) -> ChangePasswordDeps<'_> {
        self.deps_with_database(false)
    }

    fn deps_with_database(&self, database: bool) -> ChangePasswordDeps<'_> {
        let passwords: Option<&dyn UserPasswords> = database.then_some(&self.passwords);
        let sessions: Option<&dyn UiSessionRows> = database.then_some(&self.rows);
        let archive: Option<&dyn SessionArchive> = database.then_some(&self.archive);
        let eviction: Option<&dyn SessionEviction> = database.then_some(&self.eviction);
        let audit: &dyn UiSessionAudit = &self.audit;
        ChangePasswordDeps {
            passwords,
            revocation: Revocation {
                sessions,
                archive,
                eviction,
            },
            hasher: &self.hasher,
            policy: &self.policy,
            breach: &self.breach,
            audit: Some(audit),
        }
    }
}

fn request(current: &str, new: &str) -> ChangePasswordRequest {
    ChangePasswordRequest {
        current_password: SecretString::from(current),
        new_password: SecretString::from(new),
    }
}

fn ui_caller() -> UserAPIKeyAuth {
    caller(UI_TEAM, Some("u1"), Some(CALLER_TOKEN))
}

#[test]
fn change_body_required() {
    assert!(matches!(
        decode_password_change_request(b"").unwrap_err(),
        UiSessionError::Body(_)
    ));
    assert!(matches!(
        decode_password_change_request(b"not json").unwrap_err(),
        UiSessionError::Body(_)
    ));
    assert!(matches!(
        decode_password_change_request(br#"{"current_password": "a"}"#).unwrap_err(),
        UiSessionError::Fields(_)
    ));
    let decoded =
        decode_password_change_request(br#"{"current_password": "a", "new_password": "b"}"#)
            .unwrap();
    assert_eq!(decoded.current_password.expose_secret(), "a");
    assert_eq!(decoded.new_password.expose_secret(), "b");
    let duplicate = decode_password_change_request(
        br#"{"current_password": "a", "current_password": "b", "new_password": "c"}"#,
    )
    .unwrap();
    assert_eq!(duplicate.current_password.expose_secret(), "b");
}

#[test]
fn password_body_limits() {
    let exact = bounded_body(1_048_576);
    let decoded = decode_password_change_request(&exact).expect("the byte bound is inclusive");
    assert_eq!(decoded.current_password.expose_secret().len(), 524_267);
    let over = bounded_body(1_048_577);
    assert!(matches!(
        decode_password_change_request(&over).unwrap_err(),
        UiSessionError::Body(_)
    ));
    let deep = format!(
        "{}{}{}",
        "[".repeat(70),
        r#"{"current_password": "a", "new_password": "b"}"#,
        "]".repeat(70)
    );
    assert!(matches!(
        decode_password_change_request(deep.as_bytes()).unwrap_err(),
        UiSessionError::Body(_)
    ));
}

fn bounded_body(length: usize) -> Vec<u8> {
    let prefix = r#"{"current_password":""#;
    let middle = r#"","new_password":""#;
    let suffix = r#""}"#;
    let fixed = prefix.len() + middle.len() + suffix.len();
    let fields = length.saturating_sub(fixed);
    let mut body = String::with_capacity(length);
    body.push_str(prefix);
    body.push_str(&"a".repeat(fields / 2));
    body.push_str(middle);
    body.push_str(&"b".repeat(fields - fields / 2));
    body.push_str(suffix);
    assert_eq!(body.len(), length);
    body.into_bytes()
}

#[tokio::test]
async fn change_db_before_session() {
    let world = World::new();
    let error = change_password(
        &world.deps_without_db(),
        &ui_caller(),
        &request(CURRENT, NEW),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, UiSessionError::DatabaseNotConnected));
    assert_eq!(error.status_code(), 500);
    assert_eq!(
        error.detail_error().as_deref(),
        Some(
            "DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys"
        )
    );
    let non_ui = caller(OTHER_TEAM, Some("u1"), Some(CALLER_TOKEN));
    let error = change_password(&world.deps_without_db(), &non_ui, &request(CURRENT, NEW))
        .await
        .unwrap_err();
    assert!(matches!(error, UiSessionError::DatabaseNotConnected));
    assert_eq!(*world.passwords.reads.lock().unwrap(), 0);
}

#[tokio::test]
async fn change_session_kind() {
    let world = World::new();
    let non_ui = caller(OTHER_TEAM, Some("u1"), Some(CALLER_TOKEN));
    let error = change_password(&world.deps(), &non_ui, &request(CURRENT, NEW))
        .await
        .unwrap_err();
    assert!(matches!(error, UiSessionError::NotPasswordSession));
    assert_eq!(error.status_code(), 403);
    assert_eq!(*world.passwords.reads.lock().unwrap(), 0);
    let sso = caller_with_metadata(
        UI_TEAM,
        Some("u1"),
        Some(CALLER_TOKEN),
        &json!({"login_method": "sso"}),
    );
    let error = change_password(&world.deps(), &sso, &request(CURRENT, NEW))
        .await
        .unwrap_err();
    assert!(matches!(error, UiSessionError::NotPasswordSession));
    let missing = caller_with_metadata(UI_TEAM, Some("u1"), Some(CALLER_TOKEN), &json!({}));
    let error = change_password(&world.deps(), &missing, &request(CURRENT, NEW))
        .await
        .unwrap_err();
    assert!(matches!(error, UiSessionError::NotPasswordSession));
    assert_eq!(*world.passwords.reads.lock().unwrap(), 0);
}

#[test]
fn change_invalid_metadata() {
    let absent = CallerFields {
        user_id: Some("u1".to_owned()),
        team_id: Some(UI_TEAM.to_owned()),
        token: Some(SecretString::from(CALLER_TOKEN)),
        api_key: None,
        metadata: None,
        team_metadata: None,
    };
    let error = absent.is_password_login_session().unwrap_err();
    assert!(matches!(error, UiSessionError::InvalidMetadata));
    assert_eq!(error.status_code(), 500);
    assert!(error.detail_error().is_none());
}

#[tokio::test]
async fn change_missing_identity() {
    let world = World::new();
    let caller = caller(UI_TEAM, None, Some(CALLER_TOKEN));
    let error = change_password(&world.deps(), &caller, &request(CURRENT, NEW))
        .await
        .unwrap_err();
    assert!(matches!(error, UiSessionError::MissingIdentity));
    assert_eq!(error.status_code(), 400);
    assert_eq!(*world.passwords.reads.lock().unwrap(), 0);
}

#[tokio::test]
async fn change_missing_password() {
    let mut world = World::new();
    world.passwords.stored = None;
    let error = change_password(&world.deps(), &ui_caller(), &request(CURRENT, NEW))
        .await
        .unwrap_err();
    assert!(matches!(error, UiSessionError::MissingPassword));
    assert_eq!(error.status_code(), 400);
    assert!(world.hasher.hashed.lock().unwrap().is_empty());
    assert!(world.passwords.writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn change_wrong_current() {
    let mut world = World::new();
    world.hasher.verify = false;
    let error = change_password(&world.deps(), &ui_caller(), &request(CURRENT, NEW))
        .await
        .unwrap_err();
    assert!(matches!(error, UiSessionError::WrongCurrentPassword));
    assert_eq!(error.status_code(), 400);
    assert!(world.passwords.writes.lock().unwrap().is_empty());
    assert!(world.breach.checked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn change_same_password() {
    let world = World::new();
    let error = change_password(&world.deps(), &ui_caller(), &request(CURRENT, CURRENT))
        .await
        .unwrap_err();
    assert!(matches!(error, UiSessionError::SamePassword));
    assert_eq!(error.status_code(), 400);
    assert!(world.passwords.writes.lock().unwrap().is_empty());
    assert!(world.breach.checked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn change_policy_before_write() {
    let world = World::new();
    let error = change_password(&world.deps(), &ui_caller(), &request(CURRENT, "weak"))
        .await
        .unwrap_err();
    assert!(matches!(error, UiSessionError::Password(_)));
    assert_eq!(error.status_code(), 400);
    assert!(error.detail_error().is_none());
    assert!(world.hasher.hashed.lock().unwrap().is_empty());
    assert!(world.passwords.writes.lock().unwrap().is_empty());
    assert!(world.breach.checked.lock().unwrap().is_empty());
    assert!(world.audit.entries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn change_write_fields() {
    let world = World::new();
    let response = change_password(&world.deps(), &ui_caller(), &request(CURRENT, NEW))
        .await
        .unwrap();
    assert_eq!(
        response,
        ChangePasswordResponse {
            user_id: "u1".to_owned(),
            message: PASSWORD_CHANGED_MESSAGE.to_owned(),
        }
    );
    assert_eq!(
        *world.passwords.writes.lock().unwrap(),
        [format!("scrypt:test:{NEW}")]
    );
    assert_eq!(
        *world.hasher.hashed.lock().unwrap(),
        [format!("scrypt:test:{NEW}")]
    );
    assert_eq!(*world.breach.checked.lock().unwrap(), [NEW.to_owned()]);
    assert_eq!(*world.passwords.reads.lock().unwrap(), 1);
    assert_eq!(world.archive.archived.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn change_keep_current_revoke_others() {
    let mut world = World::new();
    world.rows.rows = vec![
        session_row(
            Some(CALLER_TOKEN),
            "u1",
            UI_TEAM,
            &json!({"login_method": "username_password"}),
        ),
        session_row(
            Some("other1"),
            "u1",
            UI_TEAM,
            &json!({"login_method": "username_password"}),
        ),
        session_row(
            Some("other2"),
            "u1",
            UI_TEAM,
            &json!({"login_method": "username_password"}),
        ),
    ];
    change_password(&world.deps(), &ui_caller(), &request(CURRENT, NEW))
        .await
        .unwrap();
    assert_eq!(
        *world.archive.archived.lock().unwrap(),
        [vec!["other1".to_owned(), "other2".to_owned()]]
    );
    assert_eq!(
        *world.rows.deleted.lock().unwrap(),
        ["other1".to_owned(), "other2".to_owned()]
    );
    assert_eq!(
        *world.eviction.evicted.lock().unwrap(),
        ["other1".to_owned(), "other2".to_owned()]
    );
    assert!(
        !world
            .rows
            .deleted
            .lock()
            .unwrap()
            .contains(&CALLER_TOKEN.to_owned())
    );
}

#[tokio::test]
async fn change_audit_fields_only() {
    let world = World::new();
    change_password(&world.deps(), &ui_caller(), &request(CURRENT, NEW))
        .await
        .unwrap();
    let entries = world.audit.entries.lock().unwrap();
    let entry = entries.first().expect("one audit record");
    assert_eq!(entry.object_id, "u1");
    assert_eq!(entry.action, AuditAction::Updated);
    assert_eq!(entry.table_name, AuditTable::User);
    assert!(entry.litellm_changed_by.is_none());
    assert_eq!(
        entry.litellm_proxy_admin_name.as_deref(),
        Some(LITELLM_PROXY_ADMIN_NAME)
    );
    assert!(entry.before_value.is_none());
    assert_eq!(
        entry.after_value.as_deref(),
        Some(PASSWORD_CHANGED_AUDIT_VALUES)
    );
    assert!(
        !entry
            .after_value
            .as_deref()
            .unwrap_or_default()
            .contains(NEW)
    );
    assert_eq!(entry.caller.user_id.as_deref(), Some("u1"));
}

#[tokio::test]
async fn change_write_failure_no_revoke() {
    let mut world = World::new();
    world.passwords.fail_write = true;
    world.rows.rows = vec![session_row(
        Some("other"),
        "u1",
        UI_TEAM,
        &json!({"login_method": "username_password"}),
    )];
    let error = change_password(&world.deps(), &ui_caller(), &request(CURRENT, NEW))
        .await
        .unwrap_err();
    assert!(matches!(error, UiSessionError::Store(_)));
    assert_eq!(error.status_code(), 500);
    assert!(world.rows.deleted.lock().unwrap().is_empty());
    assert!(world.archive.archived.lock().unwrap().is_empty());
    assert!(world.eviction.evicted.lock().unwrap().is_empty());
    assert!(world.audit.entries.lock().unwrap().is_empty());
    assert_eq!(*world.breach.checked.lock().unwrap(), [NEW.to_owned()]);
}

#[tokio::test]
async fn change_forced_reset_session_unchanged() {
    let mut world = World::new();
    let metadata = json!({
        "login_method": "username_password",
        "password_reset_required": true,
        "allowed_routes": ["/user/password/change", "/session/logout"],
    });
    world.rows.rows = vec![
        session_row(Some(CALLER_TOKEN), "u1", UI_TEAM, &metadata),
        session_row(
            Some("other"),
            "u1",
            UI_TEAM,
            &json!({"login_method": "username_password"}),
        ),
    ];
    let caller = caller_with_metadata(UI_TEAM, Some("u1"), Some(CALLER_TOKEN), &metadata);
    change_password(&world.deps(), &caller, &request(CURRENT, NEW))
        .await
        .unwrap();
    assert_eq!(*world.rows.deleted.lock().unwrap(), ["other".to_owned()]);
    let retained = world
        .rows
        .rows
        .iter()
        .find(|row| {
            row.token
                .as_ref()
                .map(|token| token.expose_secret().as_str())
                == Some(CALLER_TOKEN)
        })
        .expect("the calling session stays");
    let retained_metadata = serde_json::to_value(&retained.metadata).unwrap();
    assert_eq!(retained_metadata, metadata);
}

#[tokio::test]
async fn change_revocation_failure_still_success() {
    let mut world = World::new();
    world.archive.fail = true;
    world.rows.rows = vec![session_row(
        Some("other"),
        "u1",
        UI_TEAM,
        &json!({"login_method": "username_password"}),
    )];
    let response = change_password(&world.deps(), &ui_caller(), &request(CURRENT, NEW))
        .await
        .unwrap();
    assert_eq!(response.message, PASSWORD_CHANGED_MESSAGE);
    assert!(world.rows.deleted.lock().unwrap().is_empty());
    assert!(world.eviction.evicted.lock().unwrap().is_empty());
    assert_eq!(world.audit.entries.lock().unwrap().len(), 1);
    assert_eq!(world.archive.archived.lock().unwrap().len(), 1);
}
