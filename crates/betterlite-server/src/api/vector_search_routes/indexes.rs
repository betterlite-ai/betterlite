use axum::Json;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::IndexOperation::{Create, List};
use betterlite_auth::vector_index_admin::require_index_admin;
use betterlite_core::api::vector_store_registry::repository::VectorStoreDatabase as _;
use betterlite_db::auxiliary_repository::bindings::ManagedVectorStoreIndexTable;
use betterlite_db::auxiliary_repository::repository::{PrismaTableRepository, TableError};
use betterlite_db::database_faults::native::{is_native_transport_error, native_sqlstate};
use betterlite_db::database_faults::{DbError as FaultError, ErrorType};
use betterlite_db::postgres_store::errors::backend;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_openai::api::vector_store_records::records::pydantic::{
    IndexCreateRequest, IndexListObject, IndexListResponse, LiteLlmManagedVectorStoreIndex,
};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_base::json_body::decode_body;
use deadpool_postgres::GenericClient as _;
use tokio::time::timeout;
use tokio_postgres::types::Json as SqlJson;

use super::{Routes, Stores, timeout_response};
use crate::api::vector_file_routes::failure::{detail_response, internal_error};
use crate::api::vector_management_read::database::PostgresVectorDatabase;
use crate::api::vector_store_routes::projection::error_request;
use crate::error_handlers::unhandled::{UnhandledFailure, unhandled_error_response};

const LOOKUP: &str = r#"SELECT 1 FROM "LiteLLM_ManagedVectorStoreIndexTable" WHERE index_name=$1"#;
const INSERT: &str = r#"INSERT INTO "LiteLLM_ManagedVectorStoreIndexTable" AS entry
(id,index_name,litellm_params,index_info,created_by,updated_by,updated_at)
VALUES ($1,$2,$3,$4,$5,$5,CURRENT_TIMESTAMP) RETURNING row_to_json(entry)::text"#;

pub(super) async fn handle(
    state: &Routes,
    stores: &Stores,
    parts: &Parts,
    key: &UserAPIKeyAuth,
    body: Option<&[u8]>,
) -> Response {
    let request = match body.map(decode_body::<IndexCreateRequest>).transpose() {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let operation = if request.is_some() { Create } else { List };
    if let Err(error) = require_index_admin(key, operation) {
        return detail_response(403, &error.to_string());
    }
    let Some(db) = stores.database.as_ref() else {
        return detail_response(500, CommonProxyErrors::DbNotConnectedError.as_str());
    };
    if let Some(input) = request {
        let id = (stores.next_id)().to_string();
        return match timeout(
            stores.deadline,
            create(db, &input, key_identity(key).user_id, id),
        )
        .await
        {
            Ok(Ok(Some(row))) => Json(row).into_response(),
            Ok(Ok(None)) => {
                detail_response(400, &format!("Index {} already exists", input.index_name))
            }
            Ok(Err(error)) => store_failure(state, parts, &error),
            Err(_elapsed) => timeout_response(),
        };
    }
    match timeout(stores.deadline, db.indexes()).await {
        Ok(Ok(data)) => Json(IndexListResponse {
            object: IndexListObject::List,
            data,
        })
        .into_response(),
        Ok(Err(error)) => store_failure(state, parts, &error),
        Err(_elapsed) => timeout_response(),
    }
}

// B872: a repository failure keeps the original error, so the shared classifier answers an outage with its 503
#[rustfmt::skip]
fn store_failure(state: &Routes, parts: &Parts, error: &TableError) -> Response {
    let fault = match error {
        TableError::Database(source) if is_native_transport_error(source) => Some(FaultError {
            error_type: ErrorType::Connect,
            message: source.to_string(),
            code: native_sqlstate(source).map(|code| code.code().to_owned()),
            meta_code: None,
            traceback_modules: Vec::new(),
            cause: None,
        }),
        TableError::Database(_) | TableError::Batch(_) | TableError::Row(_) | TableError::MissingRow
        | TableError::RowCount { .. } | TableError::Publish { .. } => None,
    };
    let Some(outage) = &fault else { return internal_error(); };
    let message = error.to_string();
    let exception = UnhandledFailure { exception_type: "TableError", message: &message, cause: Some(outage) };
    unhandled_error_response(error_request(state, parts), &exception)
}

async fn create(
    db: &PostgresVectorDatabase,
    input: &IndexCreateRequest,
    owner: Option<&str>,
    id: String,
) -> Result<Option<LiteLlmManagedVectorStoreIndex>, TableError> {
    let repo = PrismaTableRepository::new(
        Some(db.stores.client()),
        redis_config_change_publisher(None),
        ManagedVectorStoreIndexTable,
    );
    let access = repo.access()?;
    let found = access
        .read
        .session()
        .await?
        .query_opt(LOOKUP, &[&input.index_name])
        .await
        .map_err(|source| TableError::Database(backend(source)))?;
    if found.is_some() {
        return Ok(None);
    }
    let info = input.index_info.as_ref().map(SqlJson);
    let params = SqlJson(&input.litellm_params);
    let writer = access.write.session().await?;
    let row = writer
        .query_one(INSERT, &[&id, &input.index_name, &params, &info, &owner])
        .await
        .map_err(|source| TableError::Database(backend(source)))?;
    let raw: String = row
        .try_get(0)
        .map_err(|source| TableError::Database(backend(source)))?;
    serde_json::from_str(&raw)
        .map(Some)
        .map_err(TableError::Row)
}
