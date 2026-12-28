use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::{DbRow, JsonValue, Section, SettingsStore};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::audit_events::enums::AuditAction;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::auth_context::AuthContext;
use chrono::{DateTime, FixedOffset, Utc};
use tower::ServiceExt as _;

use crate::allowed_ip_routes::audit::ConfigAudit;
use crate::allowed_ip_routes::overlay::{ConfigOverlayPort, ConfigOverlayPortError, ConfigValues};
use crate::allowed_ip_routes::state::AllowedIpState;
use crate::allowed_ip_routes::{ALLOWED_IPS, routes};
use crate::audit::service::AuditSubmission;

#[derive(Default)]
pub(super) struct FakeOverlay {
    pub(super) config: Mutex<Option<ConfigValues>>,
    pub(super) reload_error: Mutex<Option<ConfigOverlayPortError>>,
    pub(super) save_error: Mutex<Option<ConfigOverlayPortError>>,
    pub(super) reloads: Mutex<u32>,
    pub(super) saved: Mutex<Option<ConfigValues>>,
}

impl FakeOverlay {
    fn fail(slot: &Mutex<Option<ConfigOverlayPortError>>, error: ConfigOverlayPortError) {
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
    }
}

#[async_trait]
impl ConfigOverlayPort for FakeOverlay {
    async fn reload_config(&self) -> Result<ConfigValues, ConfigOverlayPortError> {
        let mut reloads = self.reloads.lock().unwrap_or_else(PoisonError::into_inner);
        *reloads = reloads.saturating_add(1);
        drop(reloads);
        let reload_error = *self
            .reload_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(error) = reload_error {
            return Err(error);
        }
        Ok(self
            .config
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .unwrap_or_default())
    }

    async fn save_config(&self, config: ConfigValues) -> Result<(), ConfigOverlayPortError> {
        *self.saved.lock().unwrap_or_else(PoisonError::into_inner) = Some(config);
        let save_error = *self
            .save_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        save_error.map_or(Ok(()), Err)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AuditRecordView {
    pub(super) action: AuditAction,
    pub(super) before: JsonValue,
    pub(super) after: JsonValue,
    pub(super) changed_by: Option<String>,
}

#[derive(Default)]
pub(super) struct FakeAudit {
    pub(super) records: Mutex<Vec<AuditRecordView>>,
}

impl ConfigAudit for FakeAudit {
    fn new_record_id(&self) -> String {
        "audit-id".to_owned()
    }

    fn record_time(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }

    fn submit(&self, record: AuditLogRecord) -> AuditSubmission {
        let view = AuditRecordView {
            action: record.action,
            before: parse_json(record.before_value),
            after: parse_json(record.updated_values),
            changed_by: record.changed_by,
        };
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(view);
        AuditSubmission::Accepted
    }
}

fn parse_json(value: Option<JsonValue>) -> JsonValue {
    match value {
        Some(JsonValue::String(text)) => serde_json::from_str(&text).unwrap_or(JsonValue::Null),
        Some(other) => other,
        None => JsonValue::Null,
    }
}

pub(super) struct Harness {
    pub(super) state: AllowedIpState,
    pub(super) overlay: Arc<FakeOverlay>,
    pub(super) audit: Arc<FakeAudit>,
    pub(super) store: Arc<Mutex<SettingsStore>>,
}

pub(super) fn harness() -> Harness {
    let store = Arc::new(Mutex::new(SettingsStore::from(Section::GeneralSettings)));
    let overlay = Arc::new(FakeOverlay::default());
    let audit = Arc::new(FakeAudit::default());
    let state_overlay: Arc<dyn ConfigOverlayPort> = Arc::<FakeOverlay>::clone(&overlay);
    let state_audit: Arc<dyn ConfigAudit> = Arc::<FakeAudit>::clone(&audit);
    let state = AllowedIpState {
        overlay: state_overlay,
        general_settings: Arc::<Mutex<SettingsStore>>::clone(&store),
        audit: state_audit,
        database_connected: true,
        store_model_in_db: true,
    };
    Harness {
        state,
        overlay,
        audit,
        store,
    }
}

impl Harness {
    pub(super) fn with_yaml(self, text: &str) -> Self {
        self.store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .load_yaml(config_from_str(text));
        self
    }

    pub(super) fn with_stored_ips(self, ips: &[&str]) -> Self {
        let mut row = BTreeMap::new();
        row.insert(ALLOWED_IPS.to_owned(), ip_array(ips));
        self.store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .apply_db_row(DbRow::GeneralSettings, row);
        self
    }

    pub(super) fn with_persisted(self, text: &str) -> Self {
        *self
            .overlay
            .config
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(config_from_str(text));
        self
    }

    pub(super) fn without_storage(mut self) -> Self {
        self.state.store_model_in_db = false;
        self
    }

    pub(super) fn without_database(mut self) -> Self {
        self.state.database_connected = false;
        self
    }

    pub(super) fn failing_reload(self, error: ConfigOverlayPortError) -> Self {
        FakeOverlay::fail(&self.overlay.reload_error, error);
        self
    }

    pub(super) fn failing_save(self, error: ConfigOverlayPortError) -> Self {
        FakeOverlay::fail(&self.overlay.save_error, error);
        self
    }

    pub(super) fn runtime(&self) -> JsonValue {
        let store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        store.get(ALLOWED_IPS).cloned().unwrap_or(JsonValue::Null)
    }

    pub(super) fn saved(&self) -> Option<ConfigValues> {
        self.overlay
            .saved
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn reloads(&self) -> u32 {
        *self
            .overlay
            .reloads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn records(&self) -> Vec<AuditRecordView> {
        self.audit
            .records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

pub(super) fn config_from_str(text: &str) -> ConfigValues {
    serde_json::from_str(text).unwrap()
}

pub(super) fn value(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

pub(super) fn ip_array(ips: &[&str]) -> JsonValue {
    JsonValue::Array(
        ips.iter()
            .map(|ip| JsonValue::String((*ip).to_owned()))
            .collect(),
    )
}

pub(super) fn identity() -> CallerIdentity {
    CallerIdentity {
        user_id: Some("user-1".to_owned()),
        api_key: None,
        metadata: None,
        team_metadata: None,
    }
}

pub(super) fn principal() -> Principal {
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"user","roles":[],"auth_method":"api_key"}"#,
    )
    .unwrap();
    let mut fields = BTreeMap::new();
    fields.insert("user_id".to_owned(), JsonData::String("user-1".to_owned()));
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    principal.source_key = SourceKey(Some(key));
    principal
}

pub(super) async fn send(
    harness: &Harness,
    method: &str,
    path: &str,
    body: &str,
    authenticated: bool,
) -> (StatusCode, JsonValue) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::from(body.to_owned()))
        .unwrap();
    if authenticated {
        request.extensions_mut().insert(AuthContext {
            principal: principal(),
        });
    }
    exchange(harness, request).await
}

pub(super) async fn post_with_content_type(
    harness: &Harness,
    path: &str,
    body: &str,
    content_type: &str,
) -> (StatusCode, JsonValue) {
    let mut request = Request::builder()
        .method("POST")
        .uri(path)
        .header(CONTENT_TYPE, content_type)
        .body(Body::from(body.to_owned()))
        .unwrap();
    request.extensions_mut().insert(AuthContext {
        principal: principal(),
    });
    exchange(harness, request).await
}

async fn exchange(harness: &Harness, request: Request<Body>) -> (StatusCode, JsonValue) {
    let response = routes(harness.state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

pub(super) fn audit_block(ips: &[&str]) -> JsonValue {
    value(&format!(
        r#"{{"allowed_ips":{}}}"#,
        serde_json::to_string(&ip_array(ips)).unwrap()
    ))
}
