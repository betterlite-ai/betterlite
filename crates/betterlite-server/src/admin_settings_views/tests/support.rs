use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType, Role};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::alert_settings::types::SlackAlertingArgs;
use betterlite_config::sections::settings::{DbRow, JsonValue};
use betterlite_db::budget_permission_rows::JsonData;
use rust_decimal::Decimal;
use tower::ServiceExt as _;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::{MakeWriter, fmt};

use super::super::ports::AlertingArgsSource;
use super::super::{AdminSettingsState, routes};
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::config_fields::ports::{ConfigFieldRowError, ConfigFieldRows};
use crate::proxy_config_state::state::ProxyConfigState;

// JSON for the tests through serde_json's parser, so no banned object path and no inferred literal type reaches the lint table
macro_rules! json {
    ($($part:tt)*) => {
        serde_json::from_str::<JsonValue>(stringify!($($part)*)).expect("the test JSON")
    };
}
pub(crate) use json;

enum FakeRow {
    Missing,
    Value(JsonValue),
    Unavailable,
    Read,
}

pub(crate) struct FakeRows {
    row: Mutex<FakeRow>,
    requested: Mutex<Vec<String>>,
}

impl Default for FakeRows {
    fn default() -> Self {
        Self {
            row: Mutex::new(FakeRow::Missing),
            requested: Mutex::new(Vec::new()),
        }
    }
}

impl FakeRows {
    pub(crate) fn set_row(&self, row: JsonValue) {
        *self.row.lock().unwrap_or_else(PoisonError::into_inner) = FakeRow::Value(row);
    }

    pub(crate) fn fail_unavailable(&self) {
        *self.row.lock().unwrap_or_else(PoisonError::into_inner) = FakeRow::Unavailable;
    }

    pub(crate) fn fail_read(&self) {
        *self.row.lock().unwrap_or_else(PoisonError::into_inner) = FakeRow::Read;
    }

    pub(crate) fn requested(&self) -> Vec<String> {
        self.requested
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl ConfigFieldRows for FakeRows {
    async fn config_param(&self, name: &str) -> Result<Option<JsonValue>, ConfigFieldRowError> {
        self.requested
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(name.to_owned());
        match &*self.row.lock().unwrap_or_else(PoisonError::into_inner) {
            FakeRow::Missing => Ok(None),
            FakeRow::Value(value) => Ok(Some(value.clone())),
            FakeRow::Unavailable => Err(ConfigFieldRowError::Unavailable),
            FakeRow::Read => Err(ConfigFieldRowError::Read),
        }
    }
}

pub(crate) struct FakeAlerting {
    args: Mutex<SlackAlertingArgs>,
}

impl FakeAlerting {
    fn new(args: SlackAlertingArgs) -> Self {
        Self {
            args: Mutex::new(args),
        }
    }

    pub(crate) fn set(&self, args: SlackAlertingArgs) {
        *self.args.lock().unwrap_or_else(PoisonError::into_inner) = args;
    }
}

impl AlertingArgsSource for FakeAlerting {
    fn current_alerting_args(&self) -> SlackAlertingArgs {
        self.args
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

pub(crate) struct Harness {
    pub(crate) state: AdminSettingsState,
    pub(crate) rows: Arc<FakeRows>,
    pub(crate) alerting: Arc<FakeAlerting>,
}

pub(crate) fn harness(yaml: &str) -> Harness {
    harness_with_store(yaml, None, true)
}

pub(crate) fn harness_with_store_row(yaml: &str, store_row: &str) -> Harness {
    harness_with_store(yaml, Some(store_row), true)
}

pub(crate) fn harness_without_database(yaml: &str) -> Harness {
    harness_with_store(yaml, None, false)
}

fn harness_with_store(yaml: &str, store_row: Option<&str>, with_database: bool) -> Harness {
    let mut config = ProxyConfigState::new(PathBuf::from("/nonexistent/config.yaml"), false);
    config.general_settings.load_yaml(object(yaml));
    if let Some(source) = store_row {
        config
            .general_settings
            .apply_db_row(DbRow::GeneralSettings, object(source));
    }
    let rows = Arc::new(FakeRows::default());
    let alerting = Arc::new(FakeAlerting::new(default_args()));
    let rows_port: Arc<dyn ConfigFieldRows> = Arc::<FakeRows>::clone(&rows);
    let alerting_port: Arc<dyn AlertingArgsSource> = Arc::<FakeAlerting>::clone(&alerting);
    let database: Option<Arc<dyn ConfigFieldRows>> = with_database.then_some(rows_port);
    let state = AdminSettingsState {
        config: Arc::new(config),
        database,
        alerting: alerting_port,
    };
    Harness {
        state,
        rows,
        alerting,
    }
}

pub(crate) fn default_args() -> SlackAlertingArgs {
    SlackAlertingArgs {
        daily_report_frequency: 43_200,
        report_check_interval: 300,
        budget_alert_ttl: 86_400,
        outage_alert_ttl: 60,
        region_outage_alert_ttl: 60,
        minor_outage_alert_threshold: 5,
        major_outage_alert_threshold: 10,
        max_outage_alert_list_size: 10,
        log_to_console: false,
        daily_user_spend_threshold: None,
        monthly_user_spend_threshold: None,
        spend_anomaly_multiplier: Decimal::new(3, 0),
        spend_anomaly_baseline_days: 7,
        spend_anomaly_min_spend: Decimal::new(10, 0),
        user_spend_check_interval: 3600,
    }
}

pub(crate) fn object(source: &str) -> BTreeMap<String, JsonValue> {
    serde_json::from_str(source).expect("a JSON object")
}

pub(crate) fn parsed(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("a JSON value")
}

pub(crate) fn entries(text: &str) -> Vec<JsonValue> {
    serde_json::from_str(text).expect("a JSON list")
}

// the entry whose key equals name: a provider list keys on name, a field list on field_name
pub(crate) fn find<'list>(entries: &'list [JsonValue], key: &str, name: &str) -> &'list JsonValue {
    entries
        .iter()
        .find(|entry| entry[key].as_str() == Some(name))
        .unwrap_or_else(|| panic!("no entry with {key} = {name}"))
}

pub(crate) async fn send(
    harness: &Harness,
    who: Option<AuthContext>,
    uri: &str,
) -> (StatusCode, String) {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(context) = who {
        builder = builder.extension(context);
    }
    let request = builder.body(Body::empty()).expect("a request");
    let response = routes(harness.state.clone())
        .oneshot(request)
        .await
        .expect("the route answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("a response body");
    (
        status,
        String::from_utf8(bytes.to_vec()).expect("utf-8 body"),
    )
}

pub(crate) fn context(subject: &str, roles: &[Role], source_key: SourceKey) -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: subject.to_owned(),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: roles.to_vec(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key,
        },
    }
}

pub(crate) fn master() -> AuthContext {
    master_caller()
}

pub(crate) fn platform_admin() -> AuthContext {
    context("jwt-user", &[Role::PlatformAdmin], SourceKey(None))
}

pub(crate) fn platform_viewer() -> AuthContext {
    context("jwt-user", &[Role::PlatformViewer], SourceKey(None))
}

pub(crate) fn key_caller(fields: &str) -> AuthContext {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).expect("key fields");
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).expect("a key record");
    context("key-owner", &[], SourceKey(Some(key)))
}

pub(crate) fn key_with(role: &str) -> AuthContext {
    key_caller(&format!(r#"{{"user_role": "{role}"}}"#))
}

#[derive(Clone, Default)]
pub(crate) struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    pub(crate) fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(bytes.to_vec()).expect("the captured log lines are UTF-8")
    }
}

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Captured {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

pub(crate) fn capture_logs() -> (Captured, DefaultGuard) {
    let buffer = Captured::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(Level::WARN)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}
