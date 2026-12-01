use std::fmt;
use std::sync::{Arc, Mutex};

use betterlite_auth::agent_policy::inference::InferenceModelKind;
use betterlite_auth::auth_admission::input::CentralChecksGate;
use betterlite_auth::auth_admission::ports::ManagedAdmission;
use betterlite_auth::central_auth_checks::input::EndUserIdResolution;
use betterlite_auth::key_context::model_access::ModelNameRules;
use betterlite_auth::pass_through_registry::PassThroughRegistry;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::model_registration::JsonObject;
use http::HeaderMap;
use secrecy::SecretString;

use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;

// the model resolver betterlite-core hands in at the call site, held by the rule the composition inserts
pub type AdmissionResolver = dyn Fn(Option<&str>, Option<&str>, Option<&str>, InferenceModelKind) -> Option<String>
    + Send
    + Sync;

// What the composition resolved before admission runs: the caller, the request facts only it knows and
// every collaborator the order calls. B052 inserts it; without one the stage is inert.
pub struct AuthAdmissionRule {
    pub auth: UserAPIKeyAuth,
    pub api_key: SecretString,
    pub force_virtual_key_checks: bool,
    pub path_model: Option<String>,
    pub path_model_name: Option<String>,
    pub cli_model: Option<String>,
    pub registry: Arc<PassThroughRegistry>,
    pub names: Arc<dyn ModelNameRules>,
    pub resolve_model: Arc<AdmissionResolver>,
    pub managed: Arc<dyn ManagedAdmission>,
    pub checks: Arc<dyn CentralChecksGate>,
    pub end_users: Arc<dyn EndUserIdResolution>,
    pub state: Arc<ServerState>,
    pub applied: Mutex<Option<UserAPIKeyAuth>>,
}

// the token never reaches the debug line, only which collaborators the rule carries
impl fmt::Debug for AuthAdmissionRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthAdmissionRule")
            .field("force_virtual_key_checks", &self.force_virtual_key_checks)
            .field("has_path_model", &self.path_model.is_some())
            .field("has_path_model_name", &self.path_model_name.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct AuthAdmissionStageInput {
    pub context: AuthContext,
    pub rule: Option<Arc<AuthAdmissionRule>>,
    pub route: String,
    pub method: Option<String>,
    pub body: JsonObject,
    pub headers: HeaderMap,
    pub query: JsonObject,
    pub forwarded_for: Option<String>,
}
