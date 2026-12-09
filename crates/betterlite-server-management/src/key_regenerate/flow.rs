use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_server_base::key_fields::decode::TypedValue;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;
use secrecy::{ExposeSecret as _, SecretString};
use subtle::ConstantTimeEq as _;

use crate::key_management::error::CaughtFailure;
use crate::key_rotation_write::service::{Regeneration, Rotation, execute_regeneration};

use super::access::{authorize, guardrail_opt_out, route_guards};
use super::error::{NEW_MASTER_REQUIRED, NO_DATABASE, NO_KEY_PASSED, http_error, missing_key};
use super::ports::{DatabaseDeps, EarlyDeps, ResourceGrants};
use super::resources::validate_resources;

// regenerate_key_fn after its two path spellings agree on a body: guards, target, master branch, lookup, authorization, writes
pub async fn regenerate_key<G>(
    early: &EarlyDeps<'_>,
    database_deps: Option<&DatabaseDeps<'_, G>>,
    path_key: Option<&str>,
    mut data: Option<&mut RegenerateKeyRequest>,
) -> Result<GenerateKeyResponse, CaughtFailure>
where
    G: ResourceGrants + ?Sized,
{
    if let Some(body) = data.as_deref() {
        route_guards(body, early.caller, early.principal)?;
    }
    // data.key wins only when truthy; a missing or empty body asks for the path or query key
    let Some(target) = body_key(data.as_deref())
        .or(path_key)
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
    else {
        return Err(http_error(400, NO_KEY_PASSED.to_owned()));
    };
    if !early.has_database {
        return Err(http_error(500, NO_DATABASE.to_owned()));
    }
    if let Some(response) = master_regeneration(early, &target, data.as_deref()).await? {
        return Ok(response);
    }
    let Some(database) = database_deps else {
        return Err(http_error(500, NO_DATABASE.to_owned()));
    };
    // any key containing "sk" is a secret; every other value is already a stored identifier
    let hashed = if target.contains("sk") {
        hash_token(&target)
    } else {
        target.clone()
    };
    regenerate_row(database, early, &target, &hashed, data).await
}

async fn master_regeneration(
    early: &EarlyDeps<'_>,
    target: &str,
    data: Option<&RegenerateKeyRequest>,
) -> Result<Option<GenerateKeyResponse>, CaughtFailure> {
    // the master branch needs a body; a bodyless master target falls through to the virtual lookup and its 404
    let Some(body) = data.filter(|_| matches_master(target, early.master_key)) else {
        return Ok(None);
    };
    let Some(new_master_key) = body
        .regenerate
        .new_master_key
        .as_ref()
        .and_then(Option::as_ref)
    else {
        return Err(http_error(400, NEW_MASTER_REQUIRED.to_owned()));
    };
    early.master.rotate(early.caller, new_master_key).await?;
    master_response(new_master_key).map(Some)
}

async fn regenerate_row<G>(
    database: &DatabaseDeps<'_, G>,
    early: &EarlyDeps<'_>,
    target: &str,
    hashed: &str,
    data: Option<&mut RegenerateKeyRequest>,
) -> Result<GenerateKeyResponse, CaughtFailure>
where
    G: ResourceGrants + ?Sized,
{
    let Some(row) = database
        .rows
        .find(hashed)
        .await
        .map_err(CaughtFailure::from)?
    else {
        return Err(missing_key(target));
    };
    guardrail_opt_out(data.as_deref(), early.principal, &row)?;
    authorize(&row, early.caller, database.teams).await?;
    if let Some(body) = data.as_deref_mut() {
        validate_resources(early.caller, database, &row, body).await?;
    }
    log_lookup(&row);
    let identity = early.caller.identity();
    let event_caller = early.caller.key_event_caller();
    let regeneration = Regeneration {
        existing: &row,
        key: target,
        hashed_key: hashed,
        data: data.as_deref(),
        caller: early
            .caller
            .delegation_caller(early.caller.is_ui_session_token()),
        event_caller: &event_caller,
        identity: &identity,
        changed_by: database.changed_by,
    };
    let rotation = Rotation {
        effects: database.effects,
        settings: database.settings,
        time: database.time,
        input: &regeneration,
    };
    execute_regeneration(&rotation)
        .await
        .map_err(CaughtFailure::from)
}

fn log_lookup(row: &LiteLLMVerificationToken) {
    tracing::info!(
        key_alias = row.key_alias.as_deref(),
        "Key regeneration requested"
    );
    tracing::debug!(
        key_alias = row.key_alias.as_deref(),
        has_token = row.token.is_some(),
        "key_in_db"
    );
}

fn body_key(data: Option<&RegenerateKeyRequest>) -> Option<&str> {
    data?
        .regenerate
        .key
        .as_ref()?
        .as_ref()
        .map(|key| key.expose_secret())
        .filter(|key| !key.is_empty())
}

// spend_tracking_utils._is_master_key: raw-only, constant-time, and never the hashed form
fn matches_master(candidate: &str, master_key: Option<&str>) -> bool {
    let Some(configured) = master_key else {
        return false;
    };
    bool::from(candidate.as_bytes().ct_eq(configured.as_bytes()))
}

// GenerateKeyResponse(key=token=key_name=new_master_key, expires=None)
fn master_response(new_master_key: &SecretString) -> Result<GenerateKeyResponse, CaughtFailure> {
    let secret = new_master_key.expose_secret().to_owned();
    let fields = BTreeMap::from([
        (String::from("key"), JsonData::String(secret.clone())),
        (String::from("token"), JsonData::String(secret.clone())),
        (String::from("key_name"), JsonData::String(secret)),
        (String::from("expires"), JsonData::Null),
    ]);
    GenerateKeyResponse::read(&TypedValue {
        json: JsonData::Object(fields),
    })
    .map_err(CaughtFailure::from)
}
