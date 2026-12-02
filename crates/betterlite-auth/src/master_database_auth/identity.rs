use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_MASTER_KEY_ALIAS;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset};
use secrecy::{ExposeSecret as _, SecretString};

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_validation::errors;
use crate::auth_key_validation::fields::end_user_fields;
use crate::auth_model_budgets::end_user::{EndUserParams, update_end_user_token};
use crate::key_context::assemble::{AssembleInput, assemble};
use crate::resolved_key::auth::ParentOtelSpan;
use crate::user_roles::UserRole;

use super::MasterOutcome;
use super::ports::MasterDatabaseDependencies;

pub(super) struct MasterIdentityRequest<'request> {
    pub master: &'request SecretString,
    pub route: &'request str,
    pub start_time: DateTime<FixedOffset>,
    pub parent_otel_span: Option<ParentOtelSpan>,
    pub end_user_params: EndUserParams,
    pub request_data: JsonObject,
}

// a valid master builds the admin identity with the stable alias, schedules its cache copy, then applies the overlay
pub(super) fn master_identity(
    deps: &MasterDatabaseDependencies<'_>,
    request: MasterIdentityRequest<'_>,
) -> Result<MasterOutcome, Box<AuthFailure>> {
    let MasterIdentityRequest {
        master,
        route,
        start_time,
        parent_otel_span,
        end_user_params,
        request_data,
    } = request;
    let alias = SecretString::from(LITELLM_PROXY_MASTER_KEY_ALIAS.to_owned());
    let fields = master_fields(&end_user_params, deps.validation.admin_name)?;
    let mut key = assemble(
        AssembleInput {
            user: None,
            api_key: &alias,
            parent_otel_span,
            valid_token_dict: fields,
            route,
            start_time,
            explicit_role: Some(UserRole::ProxyAdmin),
        },
        deps.validation.clock,
        deps.validation.service,
    )
    .map_err(|error| Box::new(errors::other(error.to_string())))?;
    // the cache receives the pre-overlay object under the master key's hash, never the alias or the raw key
    deps.cache
        .schedule(hash_token(master.expose_secret()), &key);
    update_end_user_token(&mut key, &end_user_params);
    key.extra.provenance.via_virtual_key = true;
    Ok(MasterOutcome {
        token: key,
        request_data,
    })
}

// the end-user overlay fields plus the proxy admin's user_id, which the source inserts last
fn master_fields(
    end_user_params: &EndUserParams,
    admin_name: &str,
) -> Result<BTreeMap<String, JsonData>, Box<AuthFailure>> {
    let mut fields = end_user_fields(end_user_params)?;
    fields.insert(
        "user_id".to_owned(),
        JsonData::String(admin_name.to_owned()),
    );
    Ok(fields)
}
