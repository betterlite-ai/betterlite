use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode};
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::{DbRow, JsonValue, Section, SettingsStore};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::auth_context::AuthContext;
use chrono::{DateTime, FixedOffset, Utc};
use serde::Deserialize;
use serde_json::json;
use tokio::runtime::{Builder, Runtime};
use tower::ServiceExt as _;

use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

use betterlite_server_management::allowed_ip_routes::audit::ConfigAudit;
use betterlite_server_management::allowed_ip_routes::overlay::{
    ConfigOverlayPort, ConfigOverlayPortError, ConfigValues,
};
use betterlite_server_management::allowed_ip_routes::request::decode_allowed_ip_request;
use betterlite_server_management::allowed_ip_routes::state::AllowedIpState;
use betterlite_server_management::allowed_ip_routes::{
    ADD_ALLOWED_IP_PATH, ALLOWED_IPS, DELETE_ALLOWED_IP_PATH, GET_ALLOWED_IPS_PATH, ROUTES, routes,
};
use betterlite_server_management::audit::service::AuditSubmission;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Input {
    operation: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    content_type: String,
    #[serde(default)]
    general_settings: ConfigValues,
    database_row: Option<ConfigValues>,
    #[serde(default)]
    config: ConfigValues,
    #[serde(default)]
    database_connected: bool,
    #[serde(default)]
    store_model_in_db: bool,
    #[serde(default)]
    user_id: String,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input.operation.as_str() {
            "decode" => {
                let content_type =
                    HeaderValue::try_from(input.content_type.as_str()).map_err(failure)?;
                Ok(decode_answer(&input.body, &content_type))
            }
            "routes" => Ok(routes_answer()),
            _ => runtime()?.block_on(observe(input)),
        }
    }
}

fn runtime() -> Result<Runtime, Box<HelperError>> {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(failure)
}

fn decode_answer(body: &str, content_type: &HeaderValue) -> JsonValue {
    match decode_allowed_ip_request(Some(content_type), body.as_bytes()) {
        Ok(request) => json!({
            "status": 200,
            "body": {"ip": request.ip},
            "runtime": null,
            "saved": null,
            "audit": [],
            "routes": [],
        }),
        Err(_error) => json!({
            "status": 422,
            "body": {"detail": []},
            "runtime": null,
            "saved": null,
            "audit": [],
            "routes": [],
        }),
    }
}

fn routes_answer() -> JsonValue {
    let views: Vec<JsonValue> = ROUTES
        .iter()
        .map(|route| {
            json!({
                "path": route.path,
                "method": route.method.as_str(),
                "tags": [route.tag],
                "documented": route.documented,
                "authenticated": route.authenticated,
            })
        })
        .collect();
    json!({
        "status": 200,
        "body": null,
        "runtime": null,
        "saved": null,
        "audit": [],
        "routes": views,
    })
}

struct FakeOverlay {
    config: ConfigValues,
    saved: Mutex<Option<ConfigValues>>,
}

#[async_trait]
impl ConfigOverlayPort for FakeOverlay {
    async fn reload_config(&self) -> Result<ConfigValues, ConfigOverlayPortError> {
        Ok(self.config.clone())
    }

    async fn save_config(&self, config: ConfigValues) -> Result<(), ConfigOverlayPortError> {
        *self.saved.lock().unwrap_or_else(PoisonError::into_inner) = Some(config);
        Ok(())
    }
}

#[derive(Default)]
struct FakeAudit {
    records: Mutex<Vec<JsonValue>>,
}

impl ConfigAudit for FakeAudit {
    fn new_record_id(&self) -> String {
        "audit-id".to_owned()
    }

    fn record_time(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }

    fn submit(&self, record: AuditLogRecord) -> AuditSubmission {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(json!({
                "action": record.action.as_str(),
                "before": parse_json(record.before_value),
                "after": parse_json(record.updated_values),
            }));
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

async fn observe(input: &Input) -> HelperResult {
    let overlay = Arc::new(FakeOverlay {
        config: input.config.clone(),
        saved: Mutex::new(None),
    });
    let audit = Arc::new(FakeAudit::default());
    let state_overlay: Arc<dyn ConfigOverlayPort> = Arc::<FakeOverlay>::clone(&overlay);
    let state_audit: Arc<dyn ConfigAudit> = Arc::<FakeAudit>::clone(&audit);
    let state = AllowedIpState {
        overlay: state_overlay,
        general_settings: Arc::new(Mutex::new(store_for(input))),
        audit: state_audit,
        database_connected: input.database_connected,
        store_model_in_db: input.store_model_in_db,
    };
    let (status, body) = send(&state, input).await?;
    let runtime = state
        .general_settings
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(ALLOWED_IPS)
        .cloned()
        .unwrap_or(JsonValue::Null);
    let saved = overlay
        .saved
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let audit_records = audit
        .records
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    Ok(json!({
        "status": status.as_u16(),
        "body": body,
        "runtime": runtime,
        "saved": saved,
        "audit": audit_records,
        "routes": [],
    }))
}

fn store_for(input: &Input) -> SettingsStore {
    let mut store = SettingsStore::from(Section::GeneralSettings);
    store.load_yaml(input.general_settings.clone());
    if let Some(row) = &input.database_row {
        store.apply_db_row(DbRow::GeneralSettings, ConfigValues::clone(row));
    }
    store
}

async fn send(
    state: &AllowedIpState,
    input: &Input,
) -> Result<(StatusCode, JsonValue), Box<HelperError>> {
    let (method, path) = route(input)?;
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::from(input.body.clone()))
        .map_err(failure)?;
    request.extensions_mut().insert(AuthContext {
        principal: principal(&input.user_id)?,
    });
    let response = routes(AllowedIpState::clone(state))
        .oneshot(request)
        .await
        .map_err(failure)?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(failure)?;
    let body = serde_json::from_slice::<JsonValue>(&bytes).unwrap_or(JsonValue::Null);
    Ok((status, body))
}

fn route(input: &Input) -> Result<(Method, &'static str), Box<HelperError>> {
    match input.operation.as_str() {
        "get" => Ok((Method::GET, GET_ALLOWED_IPS_PATH)),
        "add" => Ok((Method::POST, ADD_ALLOWED_IP_PATH)),
        "delete" => Ok((Method::POST, DELETE_ALLOWED_IP_PATH)),
        other => Err(failure(format!("unknown b1658 operation: {other}"))),
    }
}

fn principal(user_id: &str) -> Result<Principal, Box<HelperError>> {
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"user","roles":[],"auth_method":"api_key"}"#,
    )
    .map_err(failure)?;
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    fields.insert("user_id".to_owned(), JsonData::String(user_id.to_owned()));
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).map_err(failure)?;
    principal.source_key = SourceKey(Some(key));
    Ok(principal)
}

fn failure<Message>(message: Message) -> Box<HelperError>
where
    Message: Display,
{
    Box::new(HelperError {
        class: "RuntimeError".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: message.to_string(),
    })
}
