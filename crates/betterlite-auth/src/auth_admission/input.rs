use async_trait::async_trait;
use betterlite_models::model_registration::JsonObject;
use http::HeaderMap;
use secrecy::SecretString;

use crate::agent_policy::inference::InferenceModelKind;
use crate::auth_admission::ports::ManagedAdmission;
use crate::auth_errors::handler::AuthErrorHandler;
use crate::auth_errors::ports::AuthErrorPorts;
use crate::auth_request_policy::ip::RequestProvenance;
use crate::central_auth_checks::error::CentralChecksError;
use crate::central_auth_checks::input::EndUserIdResolution;
use crate::key_context::model_access::ModelNameRules;
use crate::pass_through_registry::PassThroughRegistry;
use crate::resolved_key::auth::UserAPIKeyAuth;

// The request facts the order reads; request_data stays the original body the error handler sees.
pub struct AuthorizeInput<'request> {
    pub token: &'request mut UserAPIKeyAuth,
    pub request_data: &'request mut JsonObject,
    pub route: &'request str,
    pub method: Option<&'request str>,
    pub headers: &'request HeaderMap,
    pub query: &'request JsonObject,
    pub path_model: Option<&'request str>,
    pub path_model_name: Option<&'request str>,
    pub cli_model: Option<&'request str>,
    pub api_key: &'request SecretString,
    pub force_virtual_key_checks: bool,
    pub provenance: RequestProvenance<'request>,
    pub scope_headers: Option<&'request HeaderMap>,
}

// The boxed stage future is Send, so the resolver it carries across an await must be too.
pub type SharedModelResolver<'resolver> = dyn Fn(Option<&str>, Option<&str>, Option<&str>, InferenceModelKind) -> Option<String>
    + Send
    + Sync
    + 'resolver;

// The installed collaborators: route check, model names, managed port, centralized checks and end users.
pub struct AdmissionDeps<'deps, Ports: AuthErrorPorts + ?Sized> {
    pub registry: &'deps PassThroughRegistry,
    pub names: &'deps dyn ModelNameRules,
    pub resolve_model: &'deps SharedModelResolver<'deps>,
    // None until B8544 installs the real port; the order refuses what it cannot check instead of skipping it
    pub managed: Option<&'deps dyn ManagedAdmission>,
    pub checks: &'deps dyn CentralChecksGate,
    pub end_users: &'deps dyn EndUserIdResolution,
    pub handler: &'deps AuthErrorHandler<'deps, Ports>,
}

// The single call into _run_centralized_common_checks, made with the authorized body.
pub struct CommonChecksRun<'request> {
    pub token: &'request mut UserAPIKeyAuth,
    pub route: &'request str,
    pub method: Option<&'request str>,
    pub headers: &'request HeaderMap,
    pub query: &'request JsonObject,
    pub body: &'request mut JsonObject,
    pub force_virtual_key_checks: bool,
}

#[async_trait]
pub trait CentralChecksGate: Send + Sync {
    async fn run(&self, request: CommonChecksRun<'_>) -> Result<(), CentralChecksError>;
}

// None in LiteLLM means the caller keeps the object it already had; Some is the identity B757 recovered.
pub enum AdmissionOutcome {
    Proceed,
    Recovered(Box<UserAPIKeyAuth>),
}
