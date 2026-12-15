use std::collections::{BTreeMap, BTreeSet};
use std::error::Error as _;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_auth::pass_through_registry::{PassThroughMetadata, PassThroughRouteType};
use betterlite_config::sections::settings::{JsonValue, SettingsStore};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::endpoints::passthrough_config_reads::caller::CallerAccess;
use betterlite_server::endpoints::passthrough_config_reads::ports::{
    ConfigEndpointsSource, GeneralSettingsReader, SettingsReadError,
};
// ast-grep-ignore: no-long-names
use betterlite_server::endpoints::passthrough_config_writes::initialize::initialize_pass_through_endpoints_in_db;
use betterlite_server::server_registries::PassThroughState;
use betterlite_server_passthrough::passthrough::route_registration::{
    PassThroughEndpoint,
    PassthroughParams,
    RouteRegistrationError,
    SharedPassThroughRoutes,
    // ast-grep-ignore: no-long-names
    initialize_pass_through_endpoints,
};
use tokio::sync::Mutex as AsyncMutex;

use super::error::EndpointInstallError;
use super::pass_through::PassThroughInstaller;
use super::state::OverlayState;
use crate::db_object_sync::ports::DbObjectStoreError;

struct RouteContext {
    state: Arc<PassThroughState>,
    environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
}

pub struct RouteInstaller {
    context: RouteContext,
    secrets: SecretLookup,
}

impl RouteInstaller {
    #[must_use]
    #[rustfmt::skip]
    pub const fn new(state: Arc<PassThroughState>, secrets: SecretLookup, environment: Arc<AsyncMutex<BTreeMap<String, String>>>) -> Self {
        Self {
            context: RouteContext { state, environment },
            secrets,
        }
    }
}

#[async_trait]
impl PassThroughInstaller for RouteInstaller {
    async fn install(&self, endpoints: &[JsonValue]) -> Result<(), EndpointInstallError> {
        let mut registered = decode_endpoints(endpoints)?;
        let environment = self.context.environment.lock().await.clone();
        registered.extend(preserved_config_endpoints(&self.context.state.routes));
        // ast-grep-ignore: no-long-names
        match initialize_pass_through_endpoints(
            &self.context.state.routes,
            &registered,
            None,
            &self.secrets,
            &environment,
        ) {
            Ok(()) => Ok(()),
            Err(error) => {
                log_registration_failure(&error);
                Err(EndpointInstallError)
            }
        }
    }
}

pub struct PassThroughLoad {
    state: Arc<PassThroughState>,
    overlay: Arc<AsyncMutex<OverlayState>>,
    environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
}

impl PassThroughLoad {
    #[must_use]
    pub const fn new(
        state: Arc<PassThroughState>,
        overlay: Arc<AsyncMutex<OverlayState>>,
        environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
    ) -> Self {
        Self {
            state,
            overlay,
            environment,
        }
    }

    pub async fn initialize_pass_through(&self) -> Result<(), DbObjectStoreError> {
        let (settings, startup, secrets) = {
            let held = self.overlay.lock().await;
            let settings = StoreGeneralSettings {
                store: held.config.general_settings.clone(),
            };
            let startup = held.startup_pass_through.clone();
            (settings, startup, held.secrets.lookup.clone())
        };
        let mapped = |error: serde_json::Error| DbObjectStoreError {
            source: Box::new(error),
        };
        let text = serde_json::to_string(&startup).map_err(mapped)?;
        let entries: Vec<JsonData> = serde_json::from_str(&text).map_err(mapped)?;
        let config = StartupEndpoints { entries };
        let environment = self.environment.lock().await.clone();
        // ast-grep-ignore: no-long-names
        initialize_pass_through_endpoints_in_db(
            &settings,
            &self.state.routes,
            &config,
            &secrets,
            &environment,
        )
        .await
        .map_err(|error| DbObjectStoreError {
            source: Box::new(error),
        })
    }
}

struct StoreGeneralSettings {
    store: SettingsStore,
}

#[async_trait]
impl GeneralSettingsReader for StoreGeneralSettings {
    async fn general_setting(
        &self,
        name: &str,
        _access: CallerAccess,
    ) -> Result<Option<JsonData>, SettingsReadError> {
        let Some(value) = self.store.db_value(name) else {
            return Ok(None);
        };
        let text = match serde_json::to_string(value) {
            Ok(text) => text,
            Err(error) => {
                tracing::error!(error = %error, setting = name, "a general setting could not be encoded");
                return Err(SettingsReadError::Unavailable);
            }
        };
        match serde_json::from_str::<JsonData>(&text) {
            Ok(data) => Ok(Some(data)),
            Err(error) => {
                tracing::error!(error = %error, setting = name, "a general setting could not be decoded");
                Err(SettingsReadError::Unavailable)
            }
        }
    }
}

struct StartupEndpoints {
    entries: Vec<JsonData>,
}

impl ConfigEndpointsSource for StartupEndpoints {
    fn configured_endpoints(&self) -> Option<&[JsonData]> {
        Some(self.entries.as_slice())
    }
}

fn decode_endpoints(
    endpoints: &[JsonValue],
) -> Result<Vec<PassThroughEndpoint>, EndpointInstallError> {
    let mut decoded = Vec::with_capacity(endpoints.len());
    for endpoint in endpoints {
        let text = match serde_json::to_string(endpoint) {
            Ok(text) => text,
            Err(error) => {
                tracing::error!(error = %error, "a pass-through endpoint could not be encoded");
                return Err(EndpointInstallError);
            }
        };
        match serde_json::from_str::<PassThroughEndpoint>(&text) {
            Ok(parsed) => decoded.push(parsed),
            Err(error) => {
                tracing::error!(error = %error, "a pass-through endpoint could not be decoded");
                return Err(EndpointInstallError);
            }
        }
    }
    Ok(decoded)
}

// LiteLLM's combined list keeps the config file entries after the database entries, so a database reload re-registers them
fn preserved_config_endpoints(routes: &SharedPassThroughRoutes) -> Vec<PassThroughEndpoint> {
    let endpoints = {
        let state = routes.lock().unwrap_or_else(PoisonError::into_inner);
        let mut seen = BTreeSet::new();
        let mut endpoints = Vec::new();
        for (key, metadata) in &state.registry.registrations {
            let Some(params) = state.endpoints.get(key) else {
                continue;
            };
            if metadata.route_type != PassThroughRouteType::Exact
                || params.config_file_path.is_none()
                || !seen.insert((metadata.endpoint_id.clone(), metadata.path.clone()))
            {
                continue;
            }
            let include_subpath = state.registry.registrations.iter().any(|(_, other)| {
                other.route_type == PassThroughRouteType::Subpath
                    && other.endpoint_id == metadata.endpoint_id
                    && other.path == metadata.path
            });
            endpoints.push(preserved_endpoint(metadata, params, include_subpath));
        }
        endpoints
    };
    endpoints
}

fn preserved_endpoint(
    metadata: &PassThroughMetadata,
    params: &PassthroughParams,
    include_subpath: bool,
) -> PassThroughEndpoint {
    PassThroughEndpoint {
        id: Some(metadata.endpoint_id.clone()),
        path: Some(metadata.path.clone()),
        target: Some(params.target.clone()),
        headers: params.custom_headers.clone(),
        forward_headers: params.forward_headers,
        merge_query_params: params.merge_query_params,
        default_query_params: params.default_query_params.clone(),
        include_subpath: Some(Json::Bool(include_subpath)),
        auth: Some(Json::Bool(metadata.auth.unwrap_or(false))),
        methods: Some(metadata.methods.clone()),
        cost_per_request: params.cost_per_request,
        guardrails: params.guardrails.clone(),
        timeout: params.timeout,
    }
}

fn log_registration_failure(error: &RouteRegistrationError) {
    if let Some(cause) = error.source() {
        tracing::error!(
            error = %error,
            cause = %cause,
            "the pass-through endpoints could not be registered"
        );
    } else {
        tracing::error!(
            error = %error,
            "the pass-through endpoints could not be registered"
        );
    }
}

mod tests;
