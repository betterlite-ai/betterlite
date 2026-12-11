use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::jwt_claims::claims::JwtClaims;
use betterlite_auth::jwt_keys::agent::NoRegisteredAgents;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_management::jwt_auth::identity::{
    ClaimIdentity, ObjectReaders, resolve_claim_identity,
};
use betterlite_server_management::jwt_auth::settings::ClaimSettings;
use betterlite_server_management::jwt_auth::verification::Authenticator as _;
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::runtime::Builder;
use tracing::subscriber;
use tracing_subscriber::layer::SubscriberExt as _;

use super::collaborators::{NoEndUsers, NoOrganizations, ScriptedAuthenticator, ScriptedIdentity};
use super::compose::composed;
use super::failures::{envelope, helper_failure};
use super::input::{Input, Mode};
use super::settings::settings_for;
use super::warnings::Warnings;

// auth_builder's composition through the production backend, or the authenticate_jwt then
// _resolve_claim_identity pair over the scripted claims and readers.
pub(crate) fn answer(input: &Input) -> HelperResult {
    let warnings = Warnings::default();
    let subscriber = tracing_subscriber::registry().with(warnings.clone());
    subscriber::with_default(subscriber, || match input.mode {
        Mode::Compose => composed(input, &warnings),
        Mode::ResolveIdentity => resolve_identity(input, &warnings),
    })
}

fn resolve_identity(input: &Input, warnings: &Warnings) -> HelperResult {
    let runtime = Builder::new_current_thread()
        .build()
        .map_err(|error| helper_failure("RuntimeError", error.to_string()))?;
    runtime.block_on(resolved(input, warnings))
}

async fn resolved(input: &Input, warnings: &Warnings) -> HelperResult {
    let settings = settings_for(&input.settings);
    let claims = ClaimSettings::from_config(&settings);
    let effects = Arc::new(Mutex::new(Vec::new()));
    let authenticator = ScriptedAuthenticator {
        claims: VerifiedClaims::new(
            input.claims.clone(),
            claims.auth.clone(),
            claims.trusted_issuers.clone(),
        ),
        effects: Arc::clone(&effects),
    };
    let token = SecretString::from(input.token.clone());
    let verified = authenticator
        .authenticate(&token)
        .await
        .map_err(|failure| envelope(&failure))?;
    let view = JwtClaims {
        claims: verified.as_ref().clone(),
        settings: &claims.auth,
        trusted_issuers: &claims.trusted_issuers,
    };
    let readers = ObjectReaders {
        orgs: Arc::new(NoOrganizations),
        identity: Arc::new(ScriptedIdentity {
            effects: Arc::clone(&effects),
        }),
        end_users: Arc::new(NoEndUsers),
    };
    let outcome = resolve_claim_identity(&view, &settings, &readers, &NoRegisteredAgents).await;
    let seen = effects
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    outcome_value(outcome, &seen, warnings.entries())
}

fn outcome_value(
    outcome: Result<ClaimIdentity, Box<AuthFailure>>,
    effects: &[&'static str],
    warnings: Vec<String>,
) -> Result<Value, Box<HelperError>> {
    let (identity, error) = match outcome {
        Ok(identity) => (
            json!({
                "user_id": identity.user_id,
                "agent_id": identity.agent_id,
                "user_object": null,
            }),
            Value::Null,
        ),
        Err(failure) => match *failure {
            AuthFailure::Proxy { exception, .. } => (
                Value::Null,
                json!({
                    "status": exception.code.parse::<i64>().ok(),
                    "type": exception.error_type,
                    "param": exception.param,
                    "code": exception.code,
                }),
            ),
            other @ (AuthFailure::BudgetExceeded { .. }
            | AuthFailure::ModelAccessDenied { .. }
            | AuthFailure::Http { .. }
            | AuthFailure::Database(_)
            | AuthFailure::Other { .. }) => return Err(envelope(&other)),
        },
    };
    Ok(json!({
        "identity": identity,
        "error": error,
        "warnings": warnings,
        "effects": effects,
    }))
}
