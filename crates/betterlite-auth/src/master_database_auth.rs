mod errors;
mod identity;
mod key_text;
pub mod ports;
mod tests;

use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset};
use secrecy::SecretString;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_validation::errors as validation_errors;
use crate::auth_key_validation::{ValidationRequest, validate_resolved_virtual_key};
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
    request: MasterDatabaseRequest,
) -> Result<MasterOutcome, Box<AuthFailure>> {
    identity::master_identity(
        deps,
        identity::MasterIdentityRequest {
            master,
            route: &request.route,
            start_time: request.start_time,
            parent_otel_span: request.parent_otel_span,
            end_user_params: request.end_user_params,
            request_data: request.request_data,
        },
    )
}

async fn nonmaster_outcome(
    deps: &MasterDatabaseDependencies<'_>,
    request: MasterDatabaseRequest,
) -> Result<MasterOutcome, Box<AuthFailure>> {
    if MASTER_KEY_ONLY_ROUTES.contains(&request.route.as_str()) {
        return Err(Box::new(errors::master_only_route(&request.route)));
    }
    if !deps.validation.has_database {
        return Err(Box::new(validation_errors::no_database()));
    }
    let end_user_params = request.end_user_params;
    let (token, presented_key) = resolved_or_fetched(
        deps,
        request.presented,
        request.resolved_token,
        &end_user_params,
    )
    .await?;
    let outcome = Box::pin(validate_resolved_virtual_key(
        deps.validation,
        ValidationRequest {
            token: Some(token),
            presented_key,
            request_data: request.request_data,
            route: request.route,
            start_time: request.start_time,
            parent_otel_span: request.parent_otel_span,
            end_user_params,
            end_user_object: request.end_user_object,
        },
    ))
    .await?;
    Ok(MasterOutcome {
        token: outcome.token,
        request_data: outcome.request_data,
    })
}

async fn resolved_or_fetched(
    deps: &MasterDatabaseDependencies<'_>,
    presented: PresentedCredential,
    resolved_token: Option<UserAPIKeyAuth>,
    end_user_params: &EndUserParams,
) -> Result<(UserAPIKeyAuth, Option<SecretString>), Box<AuthFailure>> {
    if let Some(token) = resolved_token {
        Ok((token, presented.text().cloned()))
    } else {
        let resolved = key_text::resolve_key(deps, &presented).await?;
        let mut fetched = resolved.token;
        assign_end_user_fields(&mut fetched, end_user_params);
        Ok((fetched, Some(resolved.presented)))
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
