use std::sync::Arc;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType, Role};
use betterlite_db::finops::cloudzero_settings::{CloudZeroSettings, CloudZeroSettingsWrite};
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_spend::finops::cloudzero::schedule::dry_run::{DryRunExport, DryRunSummary};
use betterlite_server_spend::finops::cloudzero_routes::backend::{
    CloudZeroBackend, CloudZeroRunError, CloudZeroStoreError, ExportRequest,
};
use betterlite_server_spend::finops::cloudzero_routes::routes;
use betterlite_server_spend::finops::cloudzero_routes::state::CloudZeroRoutesState;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::{Value, json};
use tower::ServiceExt as _;

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    scenarios: Vec<Scenario>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scenario {
    route: String,
    role: String,
    connected: bool,
    #[serde(default)]
    settings: Option<Settings>,
    #[serde(default)]
    body: Option<Value>,
    #[serde(default)]
    body_text: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    api_key: Option<String>,
    connection_id: Option<String>,
    timezone: Option<String>,
}

#[derive(Debug, thiserror::Error)]
enum ScenarioError {
    #[error("the scenario names no known route: {0}")]
    Route(String),
    #[error("the scenario names no known role: {0}")]
    Role(String),
}

struct FakeCloudZero {
    settings: Option<CloudZeroSettings>,
}

#[async_trait]
impl CloudZeroBackend for FakeCloudZero {
    async fn read_settings(&self) -> Result<Option<CloudZeroSettings>, CloudZeroStoreError> {
        Ok(self.settings.clone())
    }

    async fn write_settings(
        &self,
        _settings: CloudZeroSettingsWrite,
    ) -> Result<(), CloudZeroStoreError> {
        Ok(())
    }

    async fn delete_settings(&self) -> Result<bool, CloudZeroStoreError> {
        Ok(self.settings.is_some())
    }

    async fn dry_run(&self, _limit: Option<i64>) -> Result<DryRunExport, CloudZeroRunError> {
        Ok(DryRunExport {
            usage_data: Vec::new(),
            cbf_data: Vec::new(),
            summary: DryRunSummary::default(),
        })
    }

    async fn export(
        &self,
        settings: Option<CloudZeroSettings>,
        _request: ExportRequest,
    ) -> Result<(), CloudZeroRunError> {
        let key = settings
            .as_ref()
            .and_then(|settings| settings.api_key.as_ref());
        let connection = settings
            .as_ref()
            .and_then(|settings| settings.connection_id.as_ref());
        if key.is_some() && connection.is_some() {
            return Ok(());
        }
        Err(CloudZeroRunError::MissingConfiguration)
    }
}

fn settings_of(settings: &Settings) -> CloudZeroSettings {
    CloudZeroSettings {
        api_key: settings.api_key.as_deref().map(SecretString::from),
        connection_id: settings.connection_id.clone(),
        timezone: settings.timezone.clone(),
    }
}

fn roles_for(role: &str) -> Result<Vec<Role>, ScenarioError> {
    match role {
        "proxy_admin" => Ok(vec![Role::PlatformAdmin]),
        "admin_view" => Ok(vec![Role::PlatformViewer]),
        "internal_user" => Ok(Vec::new()),
        other => Err(ScenarioError::Role(other.to_owned())),
    }
}

fn auth_context(role: &str) -> Result<AuthContext, ScenarioError> {
    let roles = roles_for(role)?;
    Ok(AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: String::from("caller"),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles,
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey::default(),
        },
    })
}

fn method_and_uri(route: &str) -> Result<(Method, &'static str), ScenarioError> {
    match route {
        "get_settings" => Ok((Method::GET, "/cloudzero/settings")),
        "update_settings" => Ok((Method::PUT, "/cloudzero/settings")),
        "init_settings" => Ok((Method::POST, "/cloudzero/init")),
        "dry_run" => Ok((Method::POST, "/cloudzero/dry-run")),
        "export" => Ok((Method::POST, "/cloudzero/export")),
        "delete_settings" => Ok((Method::DELETE, "/cloudzero/delete")),
        other => Err(ScenarioError::Route(other.to_owned())),
    }
}

fn route_request(
    scenario: &Scenario,
) -> Result<(Method, &'static str, Option<String>), Box<HelperError>> {
    let body = match (&scenario.body_text, &scenario.body) {
        (Some(text), _) => Some(text.clone()),
        (None, Some(value)) => Some(serde_json::to_string(value)?),
        (None, None) => None,
    };
    let (method, uri) = method_and_uri(&scenario.route).or_value_error()?;
    let body = if method == Method::GET || method == Method::DELETE {
        None
    } else {
        Some(body.unwrap_or_else(|| String::from("{}")))
    };
    Ok((method, uri, body))
}

fn request_of(
    method: Method,
    uri: &str,
    body: Option<String>,
    role: &str,
) -> Result<Request<Body>, Box<HelperError>> {
    let context = auth_context(role).or_value_error()?;
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .extension(context);
    if let Some(text) = body {
        builder = builder.header("content-type", "application/json");
        return builder.body(Body::from(text)).or_value_error();
    }
    builder.body(Body::empty()).or_value_error()
}

async fn answer_scenario(scenario: &Scenario) -> Result<Value, Box<HelperError>> {
    let settings = scenario.settings.as_ref().map(settings_of);
    let backend: Option<Arc<dyn CloudZeroBackend>> = if scenario.connected {
        Some(Arc::new(FakeCloudZero { settings }))
    } else {
        None
    };
    let state = CloudZeroRoutesState { backend };
    let (method, uri, body) = route_request(scenario)?;
    let request = request_of(method, uri, body, &scenario.role)?;
    let response = routes(state).oneshot(request).await.or_value_error()?;
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .or_value_error()?;
    let body: Value = serde_json::from_slice(&bytes).or_value_error()?;
    Ok(json!({"status": status, "body": body}))
}

async fn answers(scenarios: &[Scenario]) -> Result<Vec<Value>, Box<HelperError>> {
    let mut calls = Vec::with_capacity(scenarios.len());
    for scenario in scenarios {
        calls.push(answer_scenario(scenario).await?);
    }
    Ok(calls)
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let calls = runtime.block_on(answers(&input.scenarios))?;
        Ok(json!({"calls": calls}))
    }
}
