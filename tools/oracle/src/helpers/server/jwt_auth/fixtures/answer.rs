use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_end_users::object::{EndUserObjectError, EndUserRequest};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::identity_grants::records::{IdentityLoadError, ResolvedIdentity, UserQuery};
use betterlite_auth::jwt_claims::TypedValue;
use betterlite_auth::jwt_claims::claims::JwtClaims;
use betterlite_auth::jwt_keys::agent::NoRegisteredAgents;
use betterlite_auth::jwt_provisioning::error::ProvisioningError;
use betterlite_auth::jwt_provisioning::objects::{IdentityReader, OrgReader};
use betterlite_auth::jwt_provisioning::ports::EndUserRead;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_management::jwt_auth::identity::{
    ClaimIdentity, ObjectReaders, resolve_claim_identity,
};
use betterlite_server_management::jwt_auth::result::{BuilderResult, user_api_key_auth};
use betterlite_server_management::jwt_auth::settings::ClaimSettings;
use betterlite_server_management::jwt_auth::verification::Authenticator;
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::runtime::Builder;

use super::input::{HandlerSettings, Input, Mode};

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

// user_api_key_auth_from_result over a scripted builder result, or the authenticate_jwt then
// _resolve_claim_identity pair over the scripted claims and readers.
pub(crate) fn answer(input: &Input) -> HelperResult {
    match input.mode {
        Mode::AuthorizeResult => authorize_result(input),
        Mode::ResolveIdentity => resolve_identity(input),
    }
}

fn authorize_result(input: &Input) -> HelperResult {
    let result = builder_result(input)?;
    let key = user_api_key_auth(&result).or_value_error()?;
    let text = serde_json::to_string(&key).or_value_error()?;
    let serialized: Value = serde_json::from_str(&text).or_value_error()?;
    Ok(selected(&serialized))
}

fn resolve_identity(input: &Input) -> HelperResult {
    let runtime = Builder::new_current_thread()
        .build()
        .map_err(|error| helper_failure("RuntimeError", error.to_string()))?;
    runtime.block_on(resolved(input))
}

async fn resolved(input: &Input) -> HelperResult {
    let settings = settings_for(&input.settings);
    let claims = ClaimSettings::from_config(&settings);
    let effects = Arc::new(Mutex::new(Vec::new()));
    let authenticator = ScriptedAuthenticator {
        claims: verified_claims(input, &claims)?,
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
    outcome_value(outcome, &seen)
}

fn settings_for(input: &HandlerSettings) -> Settings {
    let mut settings = Settings::default();
    settings.claims.user_id_jwt_field = input.user_id_jwt_field.clone();
    settings.claims.user_email_jwt_field = input.user_email_jwt_field.clone();
    settings.claims.user_allowed_email_domain = input.user_allowed_email_domain.clone();
    settings
}

fn verified_claims(
    input: &Input,
    claims: &ClaimSettings,
) -> Result<VerifiedClaims, Box<HelperError>> {
    let document: TypedValue = serde_json::from_value(input.claims.clone()).or_value_error()?;
    Ok(VerifiedClaims::new(
        document,
        claims.auth.clone(),
        claims.trusted_issuers.clone(),
    ))
}

fn outcome_value(
    outcome: Result<ClaimIdentity, Box<AuthFailure>>,
    effects: &[&'static str],
) -> Result<Value, Box<HelperError>> {
    match outcome {
        Ok(identity) => Ok(identity_value(&identity, effects)),
        Err(failure) => match *failure {
            AuthFailure::Proxy { exception, .. } => Ok(denied_value(&exception, effects)),
            failure @ (AuthFailure::BudgetExceeded { .. }
            | AuthFailure::ModelAccessDenied { .. }
            | AuthFailure::Http { .. }
            | AuthFailure::Database(_)
            | AuthFailure::Other { .. }) => Err(envelope(&failure)),
        },
    }
}

fn identity_value(identity: &ClaimIdentity, effects: &[&'static str]) -> Value {
    json!({
        "identity": {
            "user_id": identity.user_id,
            "agent_id": identity.agent_id,
            "user_object": null,
        },
        "error": null,
        "warnings": [],
        "effects": effects,
    })
}

fn denied_value(exception: &ProxyException, effects: &[&'static str]) -> Value {
    json!({
        "identity": null,
        "error": {
            "status": exception.code.parse::<i64>().ok(),
            "type": exception.error_type,
            "param": exception.param,
            "code": exception.code,
        },
        "warnings": [],
        "effects": effects,
    })
}

// The status dispatch.py carries from an exception: HTTPException and BudgetExceededError keep
// their status_code, while a ProxyException reaches the helper as this value instead.
fn envelope(failure: &AuthFailure) -> Box<HelperError> {
    let status = match failure {
        AuthFailure::Http { status_code, .. }
        | AuthFailure::ModelAccessDenied { status_code, .. } => Some(*status_code),
        AuthFailure::BudgetExceeded { status_code, .. } => *status_code,
        AuthFailure::Proxy { .. } | AuthFailure::Database(_) | AuthFailure::Other { .. } => None,
    };
    Box::new(HelperError {
        class: "AuthenticationError".to_owned(),
        status,
        error_type: None,
        param: None,
        code: None,
        message: failure.to_string(),
    })
}

fn helper_failure(class: &str, message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: class.to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}

struct ScriptedAuthenticator {
    claims: VerifiedClaims,
    effects: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait]
impl Authenticator for ScriptedAuthenticator {
    async fn authenticate(
        &self,
        _token: &SecretString,
    ) -> Result<VerifiedClaims, Box<AuthFailure>> {
        self.effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("authenticate");
        Ok(self.claims.clone())
    }

    fn managed_issuer_trusted(&self, _claims: &VerifiedClaims) -> bool {
        false
    }
}

struct ScriptedIdentity {
    effects: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait]
impl IdentityReader for ScriptedIdentity {
    async fn read_identity(
        &self,
        query: &UserQuery,
        _team_id: Option<&str>,
    ) -> Result<ResolvedIdentity, IdentityLoadError> {
        if query.user_id.is_some() {
            self.effects
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push("identity");
        }
        Ok(ResolvedIdentity {
            user: None,
            membership: None,
            effective_user_id: query.user_id.clone(),
        })
    }
}

struct NoOrganizations;

#[async_trait]
impl OrgReader for NoOrganizations {
    async fn by_id(&self, _org_id: &str) -> Result<Option<OrganizationTable>, ProvisioningError> {
        Ok(None)
    }

    async fn by_alias(
        &self,
        _org_alias: &str,
    ) -> Result<Option<OrganizationTable>, ProvisioningError> {
        Ok(None)
    }
}

struct NoEndUsers;

#[async_trait]
impl EndUserRead for NoEndUsers {
    async fn get_end_user_object(
        &self,
        _request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserObjectError> {
        Ok(None)
    }
}

fn builder_result(input: &Input) -> Result<BuilderResult, Box<HelperError>> {
    let claims: TypedValue = serde_json::from_value(input.claims.clone()).or_value_error()?;
    Ok(BuilderResult {
        is_proxy_admin: input.is_proxy_admin,
        team_id: input.team_id.clone(),
        team_object: None,
        user_id: input.user_id.clone(),
        user_email: input.user_email.clone(),
        user_object: None,
        org_id: input.org_id.clone(),
        end_user_id: input.end_user_id.clone(),
        token: SecretString::from(input.token.clone()),
        team_membership: None,
        claims,
        agent_id: input.agent_id.clone(),
        managed: None,
    })
}

fn selected(serialized: &Value) -> Value {
    let mut fields = serde_json::Map::new();
    for name in FIELDS {
        let value = serialized.get(name).cloned().unwrap_or(Value::Null);
        fields.insert(name.to_owned(), value);
    }
    Value::Object(fields)
}
