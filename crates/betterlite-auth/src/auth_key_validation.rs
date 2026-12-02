mod budget_checks;
pub(crate) mod errors;
pub(crate) mod fields;
mod flow;
mod result;
mod session;
mod team_member;
pub(crate) mod tests;

pub mod ports;

use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset};
use secrecy::SecretString;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_model_budgets::end_user::EndUserParams;
use crate::resolved_key::auth::{ParentOtelSpan, UserAPIKeyAuth};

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

// validate_resolved_virtual_key: a resolved key passes every shared check in the pinned order
pub async fn validate_resolved_virtual_key(
    deps: &Dependencies<'_>,
    request: ValidationRequest,
) -> Result<ValidationOutcome, Box<AuthFailure>> {
    let ValidationRequest {
        token,
        presented_key,
        mut request_data,
        route,
        start_time,
        parent_otel_span,
        end_user_params,
        end_user_object,
    } = request;
    let stage = Stage {
        route: &route,
        presented: presented_key.as_ref(),
        end_user_id: end_user_params.end_user_id.as_deref(),
    };
    let (checked, user) = Box::pin(checked_token(deps, token, &mut request_data, &stage)).await?;
    let resolved = result::assemble_result(
        deps,
        result::ResultInput {
            token: checked,
            user,
            end_user_params,
            end_user_object,
            parent_otel_span,
            route,
            start_time,
        },
        request_data,
    )?;
    Ok(ValidationOutcome {
        token: resolved.token,
        request_data: resolved.request_data,
    })
}

// a present token runs every shared check and keeps its mutations; an absent one reaches the result builder unchanged
async fn checked_token(
    deps: &Dependencies<'_>,
    token: Option<UserAPIKeyAuth>,
    request_data: &mut JsonObject,
    stage: &Stage<'_>,
) -> Result<(Option<UserAPIKeyAuth>, Option<LiteLLMUserTable>), Box<AuthFailure>> {
    let Some(mut valid) = token else {
        return Ok((None, None));
    };
    let user = flow::validate_token(deps, &mut valid, request_data, stage).await?;
    Ok((Some(valid), user))
}
