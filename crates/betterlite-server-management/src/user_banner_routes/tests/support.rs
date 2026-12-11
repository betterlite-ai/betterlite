use super::super::{BannerState, error::BannerError, model::Banner, router, store::BannerStore};
use crate::{audit::service::AuditSubmission, config_override_support::audit::ConfigOverrideAudit};
use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::worker::Rejection;
use betterlite_server_base::{
    audit_events::{
        enums::{AuditAction, AuditTable},
        record::AuditLogRecord,
    },
    auth_context::AuthContext,
};
use chrono::{DateTime, FixedOffset};
use std::sync::{Arc, Mutex};
use tower::ServiceExt as _;
use uuid::Uuid;

#[derive(Default)]
pub(super) struct Fake {
    pub(super) raw: Mutex<Option<String>>,
    pub(super) records: Mutex<Vec<AuditLogRecord>>,
    pub(super) fail_save: bool,
    pub(super) reject_audit: bool,
}

#[async_trait]
impl BannerStore for Fake {
    async fn read(&self) -> Result<Option<String>, BannerError> {
        Ok(self.raw.lock().unwrap().clone())
    }
    async fn save(&self, payload: &str) -> Result<(), BannerError> {
        if self.fail_save {
            return Err(BannerError::NoDatabase);
        }
        *self.raw.lock().unwrap() = Some(serde_json::to_string(payload).unwrap());
        Ok(())
    }
}

impl ConfigOverrideAudit for Fake {
    fn new_record_id(&self) -> String {
        "audit-id".to_owned()
    }
    fn record_time(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap()
    }
    fn submit(&self, record: AuditLogRecord) -> AuditSubmission {
        self.records.lock().unwrap().push(record);
        if self.reject_audit {
            AuditSubmission::Rejected(Rejection::QueueFull)
        } else {
            AuditSubmission::Accepted
        }
    }
}

pub(super) fn app(fake: &Arc<Fake>, database: bool) -> Router {
    let store: Arc<dyn BannerStore> = Arc::<Fake>::clone(fake);
    router(BannerState {
        store: database.then_some(store),
        audit: Arc::<Fake>::clone(fake),
        revision: Arc::new(Uuid::new_v4),
    })
}

pub(super) async fn send(
    app: Router,
    path: &str,
    body: Option<&str>,
    role: Option<&str>,
) -> (StatusCode, JsonValue) {
    let mut request = Request::builder()
        .method(if body.is_some() { "PATCH" } else { "GET" })
        .uri(path)
        .body(Body::from(body.unwrap_or("").to_owned()))
        .unwrap();
    if let Some(role_name) = role {
        let role_value = if role_name == "internal_user" {
            "team_member"
        } else {
            role_name
        };
        let source = format!(
            r#"{{"principal_type":"human","subject":"user","roles":["{role_value}"],"auth_method":"api_key"}}"#
        );
        request.extensions_mut().insert(AuthContext {
            principal: serde_json::from_str(&source).unwrap(),
        });
    }
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 100_000).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

pub(super) async fn publish_twice(fake: &Arc<Fake>) {
    let first = send(
        app(fake, true),
        "/update/user_banner",
        Some(r#"{"enabled":true,"message":"hello","severity":"error"}"#),
        Some("platform_admin"),
    )
    .await;
    assert_eq!(first.0.as_u16(), 200);
    assert_eq!(first.1["message"], "User banner updated successfully");
    let second = send(
        app(fake, true),
        "/update/user_banner",
        Some(r#"{"enabled":true,"message":"hello","severity":"error"}"#),
        Some("platform_admin"),
    )
    .await;
    assert_ne!(
        first.1["banner"]["revision"],
        second.1["banner"]["revision"]
    );
    let revision = second.1["banner"]["revision"].as_str().unwrap();
    assert_eq!(revision.len(), 32);
    assert!(
        revision
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
}

pub(super) fn assert_publication_audit(records: &[AuditLogRecord]) {
    assert_eq!(records.len(), 3);
    let record = records.last().unwrap();
    assert_eq!(record.object_id, "user_banner");
    assert_eq!(record.action, AuditAction::Updated);
    assert_eq!(record.table_name, AuditTable::UiSettings);
    let before: Banner = serde_json::from_str(
        records
            .first()
            .unwrap()
            .before_value
            .as_ref()
            .unwrap()
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(before, Banner::default());
    let after: Banner =
        serde_json::from_str(record.updated_values.as_ref().unwrap().as_str().unwrap()).unwrap();
    assert_eq!(after.message, "replacement");
}
