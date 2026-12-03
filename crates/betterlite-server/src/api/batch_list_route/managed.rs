use std::collections::BTreeMap;
use std::convert::TryFrom as _;

use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_core::api::batch_list_route::BatchListRouteInput;
use betterlite_core::api::batch_list_route::page::BatchListRouteResult;
use betterlite_core::api::file_routing_ids::batch::encode_batch_response_ids;
use betterlite_core::api::file_routing_ids::legacy::unified_batch_model_id;
use betterlite_core::api::file_routing_ids::routing::get_original_file_id;
use betterlite_db::auxiliary_repository::decoder::decode_managed_batch_record;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_exception::body::ProxyErrorBody;
use betterlite_models::decisions::Json;
use betterlite_openai::batches::records::BatchObject;
use betterlite_openai::xai_batches::transformation::BatchListObject;
use thiserror::Error;

use super::BatchListRouteState;

const DEFAULT_PAGE_LIMIT: usize = 20;

const USER_BATCHES_SQL: &str = "SELECT unified_object_id, model_object_id, file_object::text \
     FROM \"LiteLLM_ManagedObjectTable\" \
     WHERE file_purpose = 'batch' \
       AND (($1::text IS NOT NULL AND created_by = $1) \
         OR ($2::text IS NOT NULL AND api_key = $2) \
         OR team_id = ANY($3::text[])) \
     ORDER BY created_at DESC";

pub(super) fn listing_enabled(state: &BatchListRouteState) -> bool {
    state
        .server
        .config
        .sections
        .file_upload_options
        .require_managed_files
}

#[derive(Debug, Error)]
pub(super) enum ManagedListError {
    #[error(transparent)]
    Database(#[from] DbError),
    #[error("the managed batch row is not readable: {0}")]
    Row(#[source] tokio_postgres::Error),
    #[error(transparent)]
    Decode(#[from] betterlite_db::auxiliary_repository::decoder::ManagedBatchRecordError),
}

pub(super) async fn list(
    state: &BatchListRouteState,
    input: &BatchListRouteInput,
    principal: Option<&Principal>,
) -> Result<Option<BatchListRouteResult>, ManagedListError> {
    let Some(store) = state.managed_store.as_deref() else {
        return Ok(None);
    };
    let Some(caller) = principal else {
        return Ok(None);
    };
    let user_id = caller.user.as_ref().map(|user| user.id.as_str());
    let api_key = caller.credential_ref.token_id.as_deref();
    let team_ids: Vec<String> = caller.teams.iter().map(|team| team.id.clone()).collect();
    if user_id.is_none() && api_key.is_none() && team_ids.is_empty() {
        return Ok(None);
    }
    let batches = read_batches(store, user_id, api_key, &team_ids).await?;
    Ok(Some(page_for_input(batches, input)))
}

fn page_for_input(
    mut batches: Vec<(Option<String>, BatchObject)>,
    input: &BatchListRouteInput,
) -> BatchListRouteResult {
    filter_target_model(&mut batches, input);
    drop_before_cursor(&mut batches, input);
    let page_limit = page_limit(input);
    let has_more = take_page(&mut batches, page_limit);
    let mut data = Vec::with_capacity(batches.len());
    for (model_name, mut batch) in batches {
        if let Some(model_name) = model_name.as_deref() {
            encode_batch_response_ids(&mut batch, model_name);
        }
        data.push(batch);
    }
    let first_id = data.first().map(|batch| batch.id.clone());
    let last_id = data.last().map(|batch| batch.id.clone());
    BatchListRouteResult {
        data,
        object: Some(BatchListObject::List),
        first_id: Some(first_id),
        last_id: Some(last_id),
        has_more: Some(has_more),
        next_page_token: Some(None),
        extra: Default::default(),
    }
}

fn filter_target_model(
    batches: &mut Vec<(Option<String>, BatchObject)>,
    input: &BatchListRouteInput,
) {
    let target_model = input
        .query
        .target_model_names
        .as_deref()
        .or_else(|| {
            input
                .data
                .get("target_model_names")
                .and_then(|value| match value {
                    Json::Text(names) => Some(names.as_str()),
                    Json::Null
                    | Json::Bool(_)
                    | Json::Number(_)
                    | Json::List(_)
                    | Json::Object(_) => None,
                })
        })
        .map(|names| names.split(',').next().unwrap_or_default());
    batches.retain(|(model_name, _batch)| {
        target_model.is_none_or(|target| model_name.as_deref() == Some(target))
    });
}

fn drop_before_cursor(
    batches: &mut Vec<(Option<String>, BatchObject)>,
    input: &BatchListRouteInput,
) {
    let position = input
        .query
        .after
        .as_deref()
        .map(get_original_file_id)
        .and_then(|cursor| {
            batches
                .iter()
                .position(|(_model, batch)| batch.id == cursor)
        });
    if let Some(position) = position {
        batches.drain(..=position);
    }
}

fn page_limit(input: &BatchListRouteInput) -> usize {
    input
        .query
        .limit
        .and_then(|limit| usize::try_from(limit).ok())
        .unwrap_or(DEFAULT_PAGE_LIMIT)
}

fn take_page(batches: &mut Vec<(Option<String>, BatchObject)>, page_limit: usize) -> bool {
    let has_more = batches.len() > page_limit;
    batches.truncate(page_limit);
    has_more
}

async fn read_batches(
    store: &PostgresStore,
    user_id: Option<&str>,
    api_key: Option<&str>,
    team_ids: &[String],
) -> Result<Vec<(Option<String>, BatchObject)>, ManagedListError> {
    let client = store.session().await?;
    let rows = client
        .query(USER_BATCHES_SQL, &[&user_id, &api_key, &team_ids])
        .await
        .map_err(ManagedListError::Row)?;
    let mut batches = Vec::with_capacity(rows.len());
    for row in rows {
        let unified_id: String = row.try_get(0).map_err(ManagedListError::Row)?;
        let model_object_id: String = row.try_get(1).map_err(ManagedListError::Row)?;
        let file_object: String = row.try_get(2).map_err(ManagedListError::Row)?;
        let Some(mut batch) = decode_managed_batch_record::<BatchObject>(file_object.as_bytes())?
        else {
            continue;
        };
        if batch.id.is_empty() {
            batch.id = model_object_id;
        }
        let model = unified_batch_model_id(&unified_id);
        batches.push((model, batch));
    }
    Ok(batches)
}

pub(super) fn failure_response(error: &ManagedListError) -> Response {
    let body = ProxyErrorBody {
        message: error.to_string(),
        error_type: String::from("internal_server_error"),
        param: None,
        code: String::from("500"),
        provider_specific_fields: BTreeMap::default(),
    };
    super::response::ProxyErrorEnvelope {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        error: body,
    }
    .into_response()
}
