use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_backend_dispatch::ports::{
    AuthBackend as _, AuthError, AuthenticatedKey, RequestContext,
};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_user_lookup::roles::RolePermissions;
use betterlite_auth::jwt_claims::TypedValue;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_models::model_registration::JsonObject;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_management::jwt_auth::backend::Backend;
use betterlite_server_management::jwt_auth::settings::ClaimSettings;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::runtime::Builder;

use super::collaborators::{Effects, ScriptedAuthenticator, ScriptedTeamStage};
use super::failures::{envelope, helper_failure};
use super::input::Input;
use super::settings::settings_for;
use super::warnings::Warnings;

const COMPLETION_ROUTE: &str = "/v1/chat/completions";

const FIELDS: [&str; 10] = [
    "user_role",
    "user_id",
    "user_email",
    "team_id",
    "org_id",
    "end_user_id",
    "agent_id",
    "jwt_claims",
    "user_tpm_limit",
    "user_rpm_limit",
];

// auth_builder with prisma_client=None: the production backend composes authenticate_jwt,
// authorize_jwt's identity and admin gates, and the team stage the server would install.
pub(super) fn composed(input: &Input, warnings: &Warnings) -> HelperResult {
    let runtime = Builder::new_current_thread()
        .build()
        .map_err(|error| helper_failure("RuntimeError", error.to_string()))?;
    runtime.block_on(composed_value(input, warnings))
}

async fn composed_value(input: &Input, warnings: &Warnings) -> HelperResult {
    let settings = Arc::new(settings_for(&input.settings));
    let claim_settings = ClaimSettings::from_config(&settings);
    let (backend, effects) = scripted_backend(settings, claim_settings, input.claims.clone());
    let request = CompletionRequest::default();
    let token = SecretString::from(input.token.clone());
    let outcome = backend.jwt(token, request.context()).await;
    let seen = effects
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    composed_outcome(outcome, &seen, warnings)
}

fn scripted_backend(
    settings: Arc<Settings>,
    claim_settings: ClaimSettings,
    claim_values: TypedValue,
) -> (Backend, Effects) {
    let verified = VerifiedClaims::new(
        claim_values,
        claim_settings.auth.clone(),
        claim_settings.trusted_issuers.clone(),
    );
    let effects = Arc::new(Mutex::new(Vec::new()));
    let backend = Backend {
        settings,
        claims: claim_settings,
        authentication: Arc::new(ScriptedAuthenticator {
            claims: verified,
            effects: Arc::clone(&effects),
        }),
        agents: None,
        agent_lookup: None,
        team: Arc::new(ScriptedTeamStage {
            effects: Arc::clone(&effects),
        }),
        attach: None,
        users: None,
        admin_identity: None,
        permissions: RolePermissions::default(),
        database: false,
    };
    (backend, effects)
}

#[derive(Default)]
struct CompletionRequest {
    headers: IndexMap<String, String>,
    query: JsonObject,
    body: JsonObject,
}

impl CompletionRequest {
    fn context(&self) -> RequestContext<'_> {
        RequestContext {
            route: COMPLETION_ROUTE,
            method: Some("POST"),
            headers: &self.headers,
            query: &self.query,
            body: &self.body,
        }
    }
}

fn composed_outcome(
    outcome: Result<AuthenticatedKey, AuthError>,
    effects: &[&'static str],
    warnings: &Warnings,
) -> HelperResult {
    match outcome {
        Ok(key) => composed_auth(&key, effects, warnings),
        Err(failure) => composed_failure(failure, effects, warnings),
    }
}

fn composed_auth(
    key: &AuthenticatedKey,
    effects: &[&'static str],
    warnings: &Warnings,
) -> HelperResult {
    let text = serde_json::to_string(&key.token).or_value_error()?;
    let serialized: Value = serde_json::from_str(&text).or_value_error()?;
    Ok(json!({
        "auth": selected(&serialized),
        "error": Value::Null,
        "warnings": warnings.entries(),
        "effects": effects,
    }))
}

fn composed_failure(
    failure: AuthError,
    effects: &[&'static str],
    warnings: &Warnings,
) -> HelperResult {
    match failure {
        AuthError::Failure(boxed) => match *boxed {
            AuthFailure::Proxy { exception, .. } => Ok(json!({
                "auth": Value::Null,
                "error": {
                    "status": exception.code.parse::<i64>().ok(),
                    "type": exception.error_type,
                    "param": exception.param,
                    "code": exception.code,
                },
                "warnings": warnings.entries(),
                "effects": effects,
            })),
            other @ (AuthFailure::BudgetExceeded { .. }
            | AuthFailure::ModelAccessDenied { .. }
            | AuthFailure::Http { .. }
            | AuthFailure::Database(_)
            | AuthFailure::Other { .. }) => Err(envelope(&other)),
        },
        AuthError::Identity(error) => Err(helper_failure("AgentIdentityError", error.to_string())),
    }
}

fn selected(serialized: &Value) -> Value {
    let mut fields = serde_json::Map::new();
    for name in FIELDS {
        let value = serialized.get(name).cloned().unwrap_or(Value::Null);
        fields.insert(name.to_owned(), value);
    }
    Value::Object(fields)
}
