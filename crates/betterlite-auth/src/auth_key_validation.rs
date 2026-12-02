mod budget_checks;
pub(crate) mod errors;
pub(crate) mod fields;
mod flow;
pub mod request_identity;
mod result;
mod session;
mod team_member;
pub(crate) mod tests;

pub mod ports;

use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset};
use secrecy::{ExposeSecret as _, SecretString};

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_model_budgets::end_user::EndUserParams;
use crate::resolved_key::auth::{
    ApiKeySecret, AuthError, AuthExtra, AuthInput, ParentOtelSpan, UserAPIKeyAuth,
};
use crate::resolved_key::view::VerificationTokenView;
use crate::user_roles::UserRole;

use self::flow::Stage;
use self::ports::Dependencies;

pub struct ValidationRequest {
    pub token: Option<UserAPIKeyAuth>,
    pub presented_key: Option<SecretString>,
    pub request_data: JsonObject,
    pub route: String,
    pub start_time: DateTime<FixedOffset>,
    pub parent_otel_span: Option<ParentOtelSpan>,
    pub end_user_params: EndUserParams,
    pub end_user_object: Option<LiteLLMEndUserTable>,
}

#[derive(Debug)]
pub struct ValidationOutcome {
    pub token: UserAPIKeyAuth,
    pub request_data: JsonObject,
}

#[derive(Debug, thiserror::Error)]
#[error("{source}")]
pub struct ValidationFailure {
    #[source]
    pub source: Box<AuthFailure>,
    pub identity: Option<UserAPIKeyAuth>,
    pub request_data: JsonObject,
}

// The builder's direct identities: the model validator's key hashing runs, and the parent span is set after construction.
pub fn constructed_identity(
    api_key: Option<&SecretString>,
    role: Option<UserRole>,
    parent_otel_span: Option<ParentOtelSpan>,
) -> Result<UserAPIKeyAuth, AuthError> {
    let mut fields = BTreeMap::new();
    if let Some(key) = api_key {
        fields.insert(
            "api_key".to_owned(),
            JsonData::String(key.expose_secret().to_owned()),
        );
    }
    if let Some(role) = role {
        fields.insert("user_role".to_owned(), JsonData::String(role.to_string()));
    }
    let mut auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields))?;
    auth.extra.parent_otel_span = parent_otel_span;
    Ok(auth)
}

// Existing callers need only the verdict; the authentication boundary retains the failure state.
pub async fn validate_resolved_virtual_key(
    deps: &Dependencies<'_>,
    request: ValidationRequest,
) -> Result<ValidationOutcome, Box<AuthFailure>> {
    let checked = validate_with_state(deps, request).await;
    match checked {
        Ok(outcome) => Ok(outcome),
        Err(failure) => Err(failure.source),
    }
}

pub async fn validate_with_state(
    deps: &Dependencies<'_>,
    mut request: ValidationRequest,
) -> Result<ValidationOutcome, Box<ValidationFailure>> {
    validate(deps, &mut request).await.map_err(|source| {
        Box::new(ValidationFailure {
            source,
            identity: request.token,
            request_data: request.request_data,
        })
    })
}

async fn validate(
    deps: &Dependencies<'_>,
    request: &mut ValidationRequest,
) -> Result<ValidationOutcome, Box<AuthFailure>> {
    let stage = Stage {
        route: &request.route,
        presented: request.presented_key.as_ref(),
        end_user_id: request.end_user_params.end_user_id.as_deref(),
    };
    let user = if let Some(token) = request.token.as_mut() {
        flow::validate_token(deps, token, &mut request.request_data, &stage).await?
    } else {
        None
    };
    // Assembly can fail too; retain the post-validation identity until it succeeds.
    let resolved = result::assemble_result(
        deps,
        result::ResultInput {
            token: request.token.clone(),
            user,
            end_user_params: request.end_user_params.clone(),
            end_user_object: request.end_user_object.clone(),
            parent_otel_span: request.parent_otel_span.clone(),
            route: request.route.clone(),
            start_time: request.start_time,
        },
        request.request_data.clone(),
    )?;
    Ok(ValidationOutcome {
        token: resolved.token,
        request_data: resolved.request_data,
    })
}
