use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use http::HeaderMap;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::SecretString;
use thiserror::Error;

use crate::agent_policy::AgentResponse;
use crate::agent_policy::inference::InferenceModelKind;
use crate::auth_admission::error::AdmissionFailure;
use crate::auth_admission::input::{
    AdmissionDeps, AdmissionOutcome, AuthorizeInput, CentralChecksGate, CommonChecksRun,
    SharedModelResolver,
};
use crate::auth_admission::managed::AuthorizedBody;
use crate::auth_admission::order::authorize_request;
use crate::auth_admission::ports::{DestinationSeedError, ManagedAdmission, TenantDestinations};
use crate::auth_admission::redis_cache::SpendCounterRedisSource;
use crate::auth_errors::conversion::AuthFailure;
use crate::auth_errors::handler::{AuthErrorHandler, AuthErrorSettings, LogSwitches};
use crate::auth_errors::ports::{
    AuthErrorPorts, AuthLog, FailureHookCall, HookError, NoNativeProvider, ServiceFailure,
};
use crate::auth_request_models::catalog::CatalogError;
use crate::auth_request_policy::ip::RequestProvenance;
use crate::auth_route_patterns::normalize::RouteNormalizer;
use crate::central_auth_checks::error::CentralChecksError;
use crate::central_auth_checks::input::EndUserIdResolution;
use crate::key_context::model_access::ModelNameRules;
use crate::managed_admission::error::AdmissionError;
use crate::pass_through_registry::PassThroughRegistry;
use crate::rejection_provider::{DeploymentSnapshot, ProviderResolution};
use crate::resolved_key::auth::{AuthInput, UserAPIKeyAuth};

pub(super) const NO_DB_CONNECTION: &str = "no_db_connection";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Resolution {
    pub body: Option<String>,
    pub cli: Option<String>,
    pub endpoint: Option<String>,
    pub kind: InferenceModelKind,
}

// Every collaborator of the admission functions, with one event log so a test can read the whole order.
pub(super) struct World {
    events: Mutex<Vec<String>>,
    routes: RouteNormalizer,
    redactor: Redactor,
    logs: Mutex<Vec<AuthLog>>,
    hook_requests: Mutex<Vec<JsonObject>>,
    raw: Mutex<Option<String>>,
    resolved: Mutex<Option<String>>,
    resolve_error: Mutex<Option<CentralChecksError>>,
    raw_calls: AtomicUsize,
    resolve_calls: AtomicUsize,
    resolve_args: Mutex<Vec<(Option<String>, Option<String>)>>,
    checks_error: Mutex<Option<CentralChecksError>>,
    checks_bodies: Mutex<Vec<JsonObject>>,
    checks_forces: Mutex<Vec<bool>>,
    names_failure: Mutex<Option<&'static str>>,
    managed_refusal: Mutex<Option<AdmissionError>>,
    resolutions: Mutex<Vec<Resolution>>,
    resolved_model: Mutex<Option<String>>,
    seed_headers: Mutex<Vec<IndexMap<String, String>>>,
    destinations_fail: AtomicBool,
}

impl Default for World {
    fn default() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            routes: RouteNormalizer::new().expect("the route normalizer compiles"),
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor compiles"),
            logs: Mutex::new(Vec::new()),
            hook_requests: Mutex::new(Vec::new()),
            raw: Mutex::new(None),
            resolved: Mutex::new(None),
            resolve_error: Mutex::new(None),
            raw_calls: AtomicUsize::new(0),
            resolve_calls: AtomicUsize::new(0),
            resolve_args: Mutex::new(Vec::new()),
            checks_error: Mutex::new(None),
            checks_bodies: Mutex::new(Vec::new()),
            checks_forces: Mutex::new(Vec::new()),
            names_failure: Mutex::new(None),
            managed_refusal: Mutex::new(None),
            resolutions: Mutex::new(Vec::new()),
            resolved_model: Mutex::new(Some(String::from("managed-model"))),
            seed_headers: Mutex::new(Vec::new()),
            destinations_fail: AtomicBool::new(false),
        }
    }
}

impl World {
    pub(super) fn record(&self, event: String) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }

    pub(super) fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn refused_names(&self, name: &str) -> Result<(), CatalogError> {
        if *self
            .names_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            == Some(name)
        {
            return Err(CatalogError::InvalidDeployment);
        }
        Ok(())
    }

    fn refusal(&self) -> Result<(), AdmissionError> {
        self.managed_refusal
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .map_or(Ok(()), Err)
    }

    pub(super) fn set_raw(&self, raw: Option<&str>) {
        *self.raw.lock().unwrap_or_else(PoisonError::into_inner) = raw.map(str::to_owned);
    }

    pub(super) fn set_resolved(&self, resolved: Option<&str>) {
        *self.resolved.lock().unwrap_or_else(PoisonError::into_inner) = resolved.map(str::to_owned);
    }

    pub(super) fn fail_resolve(&self, error: CentralChecksError) {
        *self
            .resolve_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(error);
    }

    pub(super) fn raw_calls(&self) -> usize {
        self.raw_calls.load(Ordering::Acquire)
    }

    pub(super) fn resolve_calls(&self) -> usize {
        self.resolve_calls.load(Ordering::Acquire)
    }

    pub(super) fn resolve_args(&self) -> Vec<(Option<String>, Option<String>)> {
        self.resolve_args
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn fail_checks(&self, error: CentralChecksError) {
        *self
            .checks_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(error);
    }

    pub(super) fn checks_bodies(&self) -> Vec<JsonObject> {
        self.checks_bodies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn checks_forces(&self) -> Vec<bool> {
        self.checks_forces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn fail_normalize(&self, step: &'static str) {
        *self
            .names_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(step);
    }

    pub(super) fn refuse_admission(&self, refusal: AdmissionError) {
        *self
            .managed_refusal
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(refusal);
    }

    pub(super) fn resolutions(&self) -> Vec<Resolution> {
        self.resolutions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn set_resolved_model(&self, model: &str) {
        *self
            .resolved_model
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(model.to_owned());
    }

    pub(super) fn logs(&self) -> Vec<AuthLog> {
        self.logs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn hook_requests(&self) -> Vec<JsonObject> {
        self.hook_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn fail_destinations(&self) {
        self.destinations_fail.store(true, Ordering::Release);
    }

    pub(super) fn seed_headers(&self) -> Vec<IndexMap<String, String>> {
        self.seed_headers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn handler(&self, allow_on_outage: bool) -> AuthErrorHandler<'_, Self> {
        AuthErrorHandler {
            ports: self,
            settings: AuthErrorSettings {
                log: LogSwitches::default(),
                allow_on_outage,
                use_x_forwarded_for: false,
            },
            routes: &self.routes,
            redactor: &self.redactor,
        }
    }

    #[must_use]
    pub(super) fn resolve_model(
        &self,
        body: Option<&str>,
        cli: Option<&str>,
        endpoint: Option<&str>,
        kind: InferenceModelKind,
    ) -> Option<String> {
        self.resolutions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Resolution {
                body: body.map(str::to_owned),
                cli: cli.map(str::to_owned),
                endpoint: endpoint.map(str::to_owned),
                kind,
            });
        self.resolved_model
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl ModelNameRules for World {
    async fn normalize(&self, request_data: &mut JsonObject) -> Result<(), CatalogError> {
        self.record(String::from("normalize"));
        self.refused_names("normalize")?;
        request_data.insert(String::from("normalized"), Json::Bool(true));
        Ok(())
    }

    async fn resolve_alias(&self, request_data: &mut JsonObject) -> Result<(), CatalogError> {
        self.record(String::from("resolve_alias"));
        self.refused_names("resolve_alias")?;
        request_data.insert(String::from("alias_resolved"), Json::Bool(true));
        Ok(())
    }
}

#[async_trait]
impl ManagedAdmission for World {
    async fn admit(&self, auth: &mut UserAPIKeyAuth) -> Result<(), AdmissionError> {
        self.record(String::from("admit"));
        self.refusal()?;
        auth.extra.requires_fresh_policy = true;
        Ok(())
    }

    async fn prepare(
        &self,
        auth: &mut UserAPIKeyAuth,
        target_name: &str,
        billable: bool,
    ) -> Result<(), AdmissionError> {
        self.record(format!("prepare:{target_name}:{billable}"));
        self.refusal()?;
        auth.extra.agent_invocation_cost = Some(if billable {
            Decimal::ONE
        } else {
            Decimal::ZERO
        });
        Ok(())
    }
}

#[async_trait]
impl CentralChecksGate for World {
    async fn run(&self, request: CommonChecksRun<'_>) -> Result<(), CentralChecksError> {
        self.record(format!("checks:{}", request.force_virtual_key_checks));
        self.checks_bodies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.body.clone());
        self.checks_forces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.force_virtual_key_checks);
        let raised = self
            .checks_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(error) = raised {
            return Err(error);
        }
        request
            .body
            .insert(String::from("checks_ran"), Json::Bool(true));
        Ok(())
    }
}

#[async_trait]
impl EndUserIdResolution for World {
    fn raw_id(&self, _body: &JsonObject, _headers: &HeaderMap) -> Option<String> {
        self.raw_calls.fetch_add(1, Ordering::AcqRel);
        self.record(String::from("raw"));
        self.raw
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn resolve(
        &self,
        raw: Option<&str>,
        key_end_user_budget_id: Option<&str>,
    ) -> Result<Option<String>, CentralChecksError> {
        self.resolve_calls.fetch_add(1, Ordering::AcqRel);
        self.record(format!(
            "resolve:{}:{}",
            raw.unwrap_or("None"),
            key_end_user_budget_id.unwrap_or("None")
        ));
        self.resolve_args
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((
                raw.map(str::to_owned),
                key_end_user_budget_id.map(str::to_owned),
            ));
        let raised = self
            .resolve_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(error) = raised {
            return Err(error);
        }
        Ok(self
            .resolved
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }
}

impl TenantDestinations for World {
    fn seed(
        &self,
        _auth: &UserAPIKeyAuth,
        headers: &IndexMap<String, String>,
    ) -> Result<(), DestinationSeedError> {
        self.record(String::from("seed"));
        self.seed_headers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(headers.clone());
        if self.destinations_fail.load(Ordering::Acquire) {
            return Err(DestinationSeedError {
                source: Box::new(TelemetryFailure),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Error)]
#[error("the tenant exporter could not be built")]
pub(super) struct TelemetryFailure;

#[async_trait]
impl AuthErrorPorts for World {
    fn record_service_failure(&self, failure: &ServiceFailure<'_>) {
        self.record(format!("service_failure:{}", failure.call_type));
    }

    fn log(&self, entry: AuthLog) {
        self.logs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }

    fn seed_identity(&self, _identity: &UserAPIKeyAuth, _model: Option<&Json>) {}

    fn native_resolution(&self) -> &dyn ProviderResolution {
        &NoNativeProvider
    }

    fn router(&self) -> Option<&dyn DeploymentSnapshot> {
        None
    }

    async fn post_call_failure_hook(
        &self,
        call: FailureHookCall<'_>,
    ) -> Result<Option<AuthFailure>, HookError> {
        self.record(String::from("failure_hook"));
        self.hook_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call.request_data.clone());
        Ok(None)
    }
}

pub(super) struct DummyRedis;

pub(super) struct RedisSource {
    backend: Mutex<Option<Arc<DummyRedis>>>,
}

impl RedisSource {
    pub(super) fn new(backend: Option<Arc<DummyRedis>>) -> Self {
        Self {
            backend: Mutex::new(backend),
        }
    }
}

impl SpendCounterRedisSource for RedisSource {
    type Redis = DummyRedis;

    fn redis_cache(&self) -> Option<Arc<DummyRedis>> {
        self.backend
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

// B881's resolver is handed in by the composition; the world records the question and answers with its model.
pub(super) fn resolver(
    world: &World,
) -> impl Fn(Option<&str>, Option<&str>, Option<&str>, InferenceModelKind) -> Option<String> + '_ {
    move |body, cli, endpoint, kind| world.resolve_model(body, cli, endpoint, kind)
}

// The body the managed branch builds from, with every optional model source unset.
pub(super) fn body_request<'request>(
    body: &'request JsonObject,
    query: &'request JsonObject,
    resolve_model: &'request SharedModelResolver<'request>,
) -> AuthorizedBody<'request> {
    AuthorizedBody {
        route: "/v1/chat/completions",
        body,
        cli_model: None,
        path_model: None,
        path_model_name: None,
        query,
        resolve_model,
    }
}

pub(super) fn json_object(text: &str) -> JsonObject {
    serde_json::from_str(text).expect("the fixture decodes")
}

pub(super) fn key(text: &str) -> UserAPIKeyAuth {
    let JsonData::Object(fields) = serde_json::from_str(text).expect("the key fixture decodes")
    else {
        panic!("the key fixture is an object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key fixture constructs")
}

pub(super) fn managed_policy() -> AgentResponse {
    serde_json::from_str(
        r#"{"agent_id":"agent-1","agent_name":"Managed Agent","identity_managed":true,"agent_card_params":{}}"#,
    )
    .expect("the managed policy fixture decodes")
}

pub(super) fn proxy_exception(
    message: &str,
    error_type: &str,
    status: i64,
    param: Option<&str>,
) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: error_type.to_owned(),
        param: param.map(str::to_owned),
        code: ExceptionCode::Status(status),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

pub(super) fn no_db_exception() -> ProxyException {
    proxy_exception("the database is unreachable", NO_DB_CONNECTION, 401, None)
}

pub(super) struct Fixture {
    pub(super) token: UserAPIKeyAuth,
    pub(super) body: JsonObject,
    pub(super) api_key: SecretString,
    pub(super) headers: HeaderMap,
    pub(super) query: JsonObject,
    pub(super) route: &'static str,
    pub(super) method: Option<&'static str>,
    pub(super) path_model: Option<String>,
    pub(super) path_model_name: Option<String>,
    pub(super) cli_model: Option<String>,
    pub(super) force_virtual_key_checks: bool,
    pub(super) provenance: RequestProvenance<'static>,
    // B8544 has not installed the real managed port yet, so a test can run the order without one
    pub(super) managed_port: bool,
}

impl Fixture {
    pub(super) fn new(token: UserAPIKeyAuth) -> Self {
        Self {
            token,
            body: json_object(r#"{"model":"gpt-4"}"#),
            api_key: SecretString::from("sk-test".to_owned()),
            headers: HeaderMap::new(),
            query: JsonObject::new(),
            route: "/v1/chat/completions",
            method: Some("POST"),
            path_model: None,
            path_model_name: None,
            cli_model: None,
            force_virtual_key_checks: false,
            provenance: RequestProvenance::default(),
            managed_port: true,
        }
    }

    // the collaborators are the world itself, the registry is empty and the model resolver records its inputs
    pub(super) async fn authorize(
        &mut self,
        world: &World,
        allow_on_outage: bool,
    ) -> Result<AdmissionOutcome, AdmissionFailure> {
        let model_resolver = resolver(world);
        let resolve_model: &SharedModelResolver<'_> = &model_resolver;
        let handler = world.handler(allow_on_outage);
        let registry = PassThroughRegistry {
            root_path: String::new(),
            registrations: Vec::new(),
        };
        let managed: Option<&dyn ManagedAdmission> =
            if self.managed_port { Some(world) } else { None };
        let deps = AdmissionDeps {
            registry: &registry,
            names: world,
            resolve_model,
            managed,
            checks: world,
            end_users: world,
            handler: &handler,
        };
        let input = AuthorizeInput {
            token: &mut self.token,
            request_data: &mut self.body,
            route: self.route,
            method: self.method,
            headers: &self.headers,
            query: &self.query,
            path_model: self.path_model.as_deref(),
            path_model_name: self.path_model_name.as_deref(),
            cli_model: self.cli_model.as_deref(),
            api_key: &self.api_key,
            force_virtual_key_checks: self.force_virtual_key_checks,
            provenance: self.provenance,
            scope_headers: None,
        };
        authorize_request(input, &deps).await
    }
}
