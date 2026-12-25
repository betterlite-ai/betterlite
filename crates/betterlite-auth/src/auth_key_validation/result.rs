use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset};
use secrecy::SecretString;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_model_budgets::end_user::EndUserParams;
use crate::key_context::assemble::{AssembleInput, assemble};
use crate::resolved_key::auth::{ParentOtelSpan, UserAPIKeyAuth};

use super::errors;
use super::fields::{decimal_json, end_user_fields, json_of};
use super::ports::Dependencies;

pub(super) struct ResultInput {
    pub token: Option<UserAPIKeyAuth>,
    pub user: Option<LiteLLMUserTable>,
    pub end_user_params: EndUserParams,
    pub end_user_object: Option<LiteLLMEndUserTable>,
    pub parent_otel_span: Option<ParentOtelSpan>,
    pub route: String,
    pub start_time: DateTime<FixedOffset>,
}

pub(super) struct ResultOutput {
    pub token: UserAPIKeyAuth,
    pub request_data: JsonObject,
}

// _return_user_api_key_auth_obj over the token's nonnull fields, with the request's throttle percentage kept by hand
pub(super) fn assemble_result(
    deps: &Dependencies<'_>,
    input: ResultInput,
    request_data: JsonObject,
) -> Result<ResultOutput, Box<AuthFailure>> {
    let (token, internal_token) = resolved_token(input.token)?;
    let fields = result_fields(
        &token,
        input.end_user_object.as_ref(),
        &input.end_user_params,
    )?;
    let mut key = assemble(
        AssembleInput {
            user: input.user.as_ref(),
            api_key: &internal_token,
            parent_otel_span: input.parent_otel_span,
            valid_token_dict: fields,
            route: &input.route,
            start_time: input.start_time,
            explicit_role: None,
        },
        deps.clock,
        deps.service,
    )
    .map_err(|error| Box::new(errors::other(error.to_string())))?;
    // the builder marks the key it authenticated, and B855 owns the later common-check admission
    key.extra.provenance.via_virtual_key = true;
    Ok(ResultOutput {
        token: key,
        request_data,
    })
}

// both guards of the source: no token at all is a plain Exception, and a token without its own key is a 401
fn resolved_token(
    candidate: Option<UserAPIKeyAuth>,
) -> Result<(UserAPIKeyAuth, SecretString), Box<AuthFailure>> {
    let Some(token) = candidate else {
        return Err(Box::new(errors::other(
            "Invalid proxy server token passed".to_owned(),
        )));
    };
    let Some(internal_token) = token.view.token.token.clone() else {
        return Err(Box::new(AuthFailure::Http {
            detail: "Invalid API key, no token associated".to_owned(),
            param: None,
            status_code: 401,
            invalid_virtual_key: false,
        }));
    };
    Ok((token, internal_token))
}

// the dict the result object is built from: the token's nonnull fields, the request's throttle, and the end-user overlay
pub(super) fn result_fields(
    token: &UserAPIKeyAuth,
    end_user_object: Option<&LiteLLMEndUserTable>,
    end_user_params: &EndUserParams,
) -> Result<BTreeMap<String, JsonData>, Box<AuthFailure>> {
    let mut fields = token_fields(token)?;
    fields.remove("token");
    if let Some(percentage) = token.extra.budget_throttle_pct {
        fields.insert("budget_throttle_pct".to_owned(), decimal_json(percentage)?);
    }
    if end_user_object.is_some() {
        fields.extend(end_user_fields(end_user_params)?);
        if let Some(permission) = end_user_object.and_then(|row| row.object_permission.as_ref()) {
            fields.insert(
                "end_user_object_permission".to_owned(),
                json_of(permission)?,
            );
        }
    }
    Ok(fields)
}

// model_dump(exclude_none=True): a null field is absent from the dict the result object is built from
fn token_fields(token: &UserAPIKeyAuth) -> Result<BTreeMap<String, JsonData>, Box<AuthFailure>> {
    let JsonData::Object(mut fields) = json_of(token)? else {
        return Err(Box::new(errors::other(
            "the token does not serialize to an object".to_owned(),
        )));
    };
    fields.retain(|_name, value| !matches!(value, JsonData::Null));
    Ok(fields)
}
