use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::StatusCode;
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType, Role};
use betterlite_db::finops::vantage_settings::{VantageSettings, VantageSettingsWrite};
use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_spend::finops::focus::error::ScheduleError;
use betterlite_server_spend::finops::focus::export_schedule::ScheduleTrigger;
use betterlite_server_spend::finops::vantage::error::VantageExportError;
use betterlite_server_spend::finops::vantage::export::VantageExportLogger;
use betterlite_server_spend::finops::vantage::store::{VantageCallbackList, VantageLoggers};
use betterlite_server_spend::finops::vantage_routes::store::{
    VantageSettingsStore, VantageStoreError,
};
use betterlite_server_spend::finops::vantage_routes::{
    DELETE_PATH, INIT_PATH, SETTINGS_PATH, VantageRoutesState, router,
};
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Builder;
use tower::ServiceExt as _;

type Failure = Box<HelperError>;

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    route: Route,
    caller: Caller,
    database: bool,
    settings: Option<Row>,
    body: Option<String>,
    registered: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Route {
    Get,
    Update,
    Init,
    Delete,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Caller {
    #[serde(rename = "user_id")]
    _user_id: String,
    user_role: String,
    #[serde(rename = "team_id")]
    _team_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    api_key: Option<String>,
    integration_token: Option<String>,
    base_url: Option<String>,
}

impl Row {
    fn settings(&self) -> VantageSettings {
        VantageSettings {
            api_key: self.api_key.clone().map(secrecy::SecretString::from),
            integration_token: self
                .integration_token
                .clone()
                .map(secrecy::SecretString::from),
            base_url: self.base_url.clone(),
        }
    }
}

struct MemoryStore {
    settings: Mutex<Option<VantageSettings>>,
}

impl MemoryStore {
    fn new(row: Option<&Row>) -> Self {
        Self {
            settings: Mutex::new(row.map(Row::settings)),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<VantageSettings>> {
        self.settings.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl VantageSettingsStore for MemoryStore {
    async fn load(&self) -> Result<Option<VantageSettings>, VantageStoreError> {
        Ok(self.lock().clone())
    }

    async fn save(&self, settings: &VantageSettingsWrite) -> Result<(), VantageStoreError> {
        *self.lock() = Some(VantageSettings {
            api_key: Some(settings.api_key.clone()),
            integration_token: Some(settings.integration_token.clone()),
            base_url: Some(settings.base_url.clone()),
        });
        Ok(())
    }

    async fn delete(&self) -> Result<bool, VantageStoreError> {
        Ok(self.lock().take().is_some())
    }
}

struct ProbeLogger;

impl VantageExportLogger for ProbeLogger {
    fn registration_identity(&self) -> CallbackIdentity {
        let mut attributes = IndexMap::new();
        attributes.insert(
            "export_format".to_owned(),
            Attribute::Text("csv".to_owned()),
        );
        CallbackIdentity {
            class_name: "VantageLogger".to_owned(),
            attributes,
        }
    }

    fn scheduler_trigger(&self) -> Result<ScheduleTrigger, ScheduleError> {
        Ok(ScheduleTrigger::Cron {
            hour: None,
            minute: 0,
            second: 0,
        })
    }

    fn initialize_focus_export_job(&self) -> BoxFuture<'_, Result<(), VantageExportError>> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn export_usage_data(
        &self,
        _limit: Option<i64>,
        _start_time_utc: Option<DateTime<Utc>>,
        _end_time_utc: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, Result<(), VantageExportError>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let answers = runtime.block_on(async {
            let mut answers = Vec::with_capacity(input.calls.len());
            for call in &input.calls {
                answers.push(answer(call).await?);
            }
            Ok::<_, Failure>(answers)
        })?;
        Ok(Value::Array(answers))
    }
}

async fn answer(call: &Call) -> Result<Value, Failure> {
    let loggers = Arc::new(VantageLoggers::new());
    if call.registered {
        loggers.register(Arc::new(ProbeLogger), VantageCallbackList::Callbacks);
    }
    let memory = call
        .database
        .then(|| Arc::new(MemoryStore::new(call.settings.as_ref())));
    let store = memory
        .as_ref()
        .map(|memory| Arc::clone(memory) as Arc<dyn VantageSettingsStore>);
    let app = router(VantageRoutesState {
        store,
        loggers: Arc::clone(&loggers),
    });
    let context = caller(&call.caller.user_role);
    let (status, body) = send(app, route_request(call, &context)?).await?;
    let after = match &memory {
        Some(memory) => Some(after_view(memory).await?),
        None => None,
    };
    Ok(json!({
        "status": status.as_u16(),
        "body": serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null),
        "after": after,
        "callbacks": loggers.has_registered_in(VantageCallbackList::Callbacks),
    }))
}

// The state the case left behind, read through the GET route a dashboard would call.
async fn after_view(memory: &Arc<MemoryStore>) -> Result<Value, Failure> {
    let store = Some(Arc::clone(memory) as Arc<dyn VantageSettingsStore>);
    let app = router(VantageRoutesState {
        store,
        loggers: Arc::new(VantageLoggers::new()),
    });
    let request = Request::builder()
        .method("GET")
        .uri(SETTINGS_PATH)
        .body(Body::empty())
        .or_config_error()?;
    let (status, body) = send(app, with_caller(request, &caller("proxy_admin"))).await?;
    Ok(json!({
        "status": status.as_u16(),
        "body": serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null),
    }))
}

fn caller(role: &str) -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: "oracle".to_owned(),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: roles(role),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey::default(),
        },
    }
}

fn roles(role: &str) -> Vec<Role> {
    match role {
        "proxy_admin" => vec![Role::PlatformAdmin],
        "proxy_admin_viewer" => vec![Role::PlatformViewer],
        "org_admin" => vec![Role::OrgAdmin],
        _ => Vec::new(),
    }
}

fn route_request(call: &Call, context: &AuthContext) -> Result<Request<Body>, Failure> {
    let (method, path) = match call.route {
        Route::Get => ("GET", SETTINGS_PATH),
        Route::Update => ("PUT", SETTINGS_PATH),
        Route::Init => ("POST", INIT_PATH),
        Route::Delete => ("DELETE", DELETE_PATH),
    };
    let body = match &call.body {
        Some(text) => Body::from(text.clone()),
        None => Body::empty(),
    };
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(body)
        .or_config_error()?;
    Ok(with_caller(request, context))
}

fn with_caller(mut request: Request<Body>, context: &AuthContext) -> Request<Body> {
    request.extensions_mut().insert(context.clone());
    request
}

async fn send(app: Router, request: Request<Body>) -> Result<(StatusCode, Vec<u8>), Failure> {
    let response = app.oneshot(request).await.or_config_error()?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .or_config_error()?;
    Ok((status, bytes.to_vec()))
}
