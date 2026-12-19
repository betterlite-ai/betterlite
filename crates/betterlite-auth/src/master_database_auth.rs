mod errors;
mod identity;
mod key_text;
pub mod ports;
mod tests;

use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_MASTER_KEY_ALIAS;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset};
use secrecy::ExposeSecret as _;
use std::fmt;
use std::mem;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_errors::request_state::JsonKeys;
use crate::auth_key_validation::errors as validation_errors;
use crate::auth_key_validation::{ValidationFailure, ValidationRequest, validate_with_state};
use crate::auth_model_budgets::end_user::EndUserParams;
use crate::management_routes::MASTER_KEY_ONLY_ROUTES;
use crate::resolved_key::auth::{ParentOtelSpan, UserAPIKeyAuth};

use self::ports::{ConfiguredMaster, MasterDatabaseDependencies, PresentedCredential};

// master_and_database: the master branch, then the master-only and database gates, then the resolved-key validation
pub struct MasterDatabaseRequest {
    pub presented: PresentedCredential,
    pub is_master_key_valid: bool,
    pub resolved_token: Option<UserAPIKeyAuth>,
    pub request_data: JsonObject,
    pub route: String,
    pub start_time: DateTime<FixedOffset>,
    pub parent_otel_span: Option<ParentOtelSpan>,
    pub end_user_params: EndUserParams,
    pub end_user_object: Option<LiteLLMEndUserTable>,
}

pub struct MasterOutcome {
    pub token: UserAPIKeyAuth,
    pub request_data: JsonObject,
}

impl fmt::Debug for MasterOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MasterOutcome")
            .field("token", &self.token)
            .field("request_data", &JsonKeys(&self.request_data))
            .finish()
    }
}

// The master record the master branch assembles carries the stable alias as its api_key, never the raw key.
#[must_use]
pub fn is_master_record(token: &UserAPIKeyAuth) -> bool {
    let Some(alias) = token.view.token.token.as_ref() else {
        return false;
    };
    alias.expose_secret() == LITELLM_PROXY_MASTER_KEY_ALIAS
}

pub async fn master_database_auth(
    deps: &MasterDatabaseDependencies<'_>,
    request: MasterDatabaseRequest,
) -> Result<MasterOutcome, Box<AuthFailure>> {
    match resolve_with_state(deps, request).await {
        Ok(outcome) => Ok(outcome),
        Err(failure) => Err(failure.source),
    }
}

pub async fn resolve_with_state(
    deps: &MasterDatabaseDependencies<'_>,
    mut request: MasterDatabaseRequest,
) -> Result<MasterOutcome, Box<ValidationFailure>> {
    let outcome = match deps.master_key {
        ConfiguredMaster::Text(master) if request.is_master_key_valid => identity::master_identity(
            deps,
            identity::MasterIdentityRequest {
                master,
                route: &request.route,
                start_time: request.start_time,
                parent_otel_span: request.parent_otel_span.clone(),
                end_user_params: request.end_user_params.clone(),
                request_data: request.request_data.clone(),
            },
        ),
        ConfiguredMaster::Text(_) => Box::pin(nonmaster_outcome(deps, &mut request)).await,
        ConfiguredMaster::NonString(kind) => Err(Box::new(errors::invalid_master_type(kind))),
    };
    outcome.map_err(|source| {
        Box::new(ValidationFailure {
            source,
            identity: request.resolved_token,
            request_data: request.request_data,
        })
    })
}

async fn nonmaster_outcome(
    deps: &MasterDatabaseDependencies<'_>,
    request: &mut MasterDatabaseRequest,
) -> Result<MasterOutcome, Box<AuthFailure>> {
    if MASTER_KEY_ONLY_ROUTES.contains(&request.route.as_str()) {
        return Err(Box::new(errors::master_only_route(&request.route)));
    }
    if !deps.validation.has_database {
        return Err(Box::new(validation_errors::no_database()));
    }
    if request.resolved_token.is_none() {
        let resolved = key_text::resolve_key(deps, &request.presented).await?;
        let mut fetched = resolved.token;
        assign_end_user_fields(&mut fetched, &request.end_user_params);
        request.resolved_token = Some(fetched);
        request.presented = PresentedCredential::Text(resolved.presented);
    }
    let checked = Box::pin(validate_with_state(
        deps.validation,
        ValidationRequest {
            token: request.resolved_token.take(),
            presented_key: request.presented.text().cloned(),
            request_data: mem::take(&mut request.request_data),
            route: request.route.clone(),
            start_time: request.start_time,
            parent_otel_span: request.parent_otel_span.clone(),
            end_user_params: request.end_user_params.clone(),
            end_user_object: request.end_user_object.clone(),
        },
    ))
    .await;
    match checked {
        Ok(outcome) => Ok(MasterOutcome {
            token: outcome.token,
            request_data: outcome.request_data,
        }),
        Err(failed) => {
            request.resolved_token = failed.identity;
            request.request_data = failed.request_data;
            Err(failed.source)
        }
    }
}

// the five request-level end-user fields are assigned directly, so an absent one clears the resolved value
fn assign_end_user_fields(token: &mut UserAPIKeyAuth, params: &EndUserParams) {
    token.view.end_user_id.clone_from(&params.end_user_id);
    token.view.end_user_tpm_limit = params.end_user_tpm_limit;
    token.view.end_user_rpm_limit = params.end_user_rpm_limit;
    token.view.end_user_tpd_limit = params.end_user_tpd_limit;
    token
        .extra
        .allowed_model_region
        .clone_from(&params.allowed_model_region);
}
