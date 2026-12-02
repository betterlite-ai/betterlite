mod errors;
mod identity;
mod key_text;
pub mod ports;
mod tests;

use std::mem;

use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset};
use secrecy::SecretString;

use crate::auth_errors::conversion::AuthFailure;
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

#[derive(Debug)]
pub struct MasterOutcome {
    pub token: UserAPIKeyAuth,
    pub request_data: JsonObject,
}

pub async fn master_database_auth(
    deps: &MasterDatabaseDependencies<'_>,
    request: MasterDatabaseRequest,
) -> Result<MasterOutcome, Box<AuthFailure>> {
    resolve_with_state(deps, request)
        .await
        .map_err(|failure| failure.source)
}

pub async fn resolve_with_state(
    deps: &MasterDatabaseDependencies<'_>,
    mut request: MasterDatabaseRequest,
) -> Result<MasterOutcome, Box<ValidationFailure>> {
    resolve(deps, &mut request).await.map_err(|source| {
        Box::new(ValidationFailure {
            source,
            identity: request.resolved_token,
            request_data: request.request_data,
        })
    })
}

async fn resolve(
    deps: &MasterDatabaseDependencies<'_>,
    request: &mut MasterDatabaseRequest,
) -> Result<MasterOutcome, Box<AuthFailure>> {
    let master = match deps.master_key {
        ConfiguredMaster::Text(key) => key,
        ConfiguredMaster::NonString(kind) => {
            return Err(Box::new(errors::invalid_master_type(kind)));
        }
    };
    if request.is_master_key_valid {
        return master_outcome(deps, master, request);
    }
    Box::pin(nonmaster_outcome(deps, request)).await
}

fn master_outcome(
    deps: &MasterDatabaseDependencies<'_>,
    master: &SecretString,
    request: &MasterDatabaseRequest,
) -> Result<MasterOutcome, Box<AuthFailure>> {
    identity::master_identity(
        deps,
        identity::MasterIdentityRequest {
            master,
            route: &request.route,
            start_time: request.start_time,
            parent_otel_span: request.parent_otel_span.clone(),
            end_user_params: request.end_user_params.clone(),
            request_data: request.request_data.clone(),
        },
    )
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
    validate_request(deps, request).await
}

async fn validate_request(
    deps: &MasterDatabaseDependencies<'_>,
    request: &mut MasterDatabaseRequest,
) -> Result<MasterOutcome, Box<AuthFailure>> {
    let checked = validate_with_state(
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
    )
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
