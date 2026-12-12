use axum::Json;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::{IndexOperation, require_index_admin};
use betterlite_core::api::vector_store_registry::repository::VectorStoreDatabase as _;
use betterlite_db::auxiliary_repository::bindings::ManagedVectorStoreIndexTable;
use betterlite_db::auxiliary_repository::repository::{PrismaTableRepository, TableError};
use betterlite_db::postgres_store::errors::backend;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_openai::api::vector_store_records::records::pydantic::{
    IndexCreateRequest, IndexListObject, IndexListResponse, LiteLlmManagedVectorStoreIndex,
};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_base::json_body::decode_body;
use deadpool_postgres::GenericClient as _;
use tokio_postgres::types::Json as SqlJson;
use uuid::Uuid;

use crate::api::vector_file_routes::failure::{detail_response, internal_error};
use crate::api::vector_management_read::database::PostgresVectorDatabase;

const LOOKUP: &str = r#"SELECT 1 FROM "LiteLLM_ManagedVectorStoreIndexTable" WHERE index_name=$1"#;
const INSERT: &str = r#"INSERT INTO "LiteLLM_ManagedVectorStoreIndexTable" AS entry
(id,index_name,litellm_params,index_info,created_by,updated_by,updated_at)
VALUES ($1,$2,$3,$4,$5,$5,CURRENT_TIMESTAMP) RETURNING row_to_json(entry)::text"#;

pub(super) async fn handle(
    database: Option<&PostgresVectorDatabase>,
    key: &UserAPIKeyAuth,
    body: Option<&[u8]>,
) -> Response {
    let request = match body.map(decode_body::<IndexCreateRequest>).transpose() {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let operation = if request.is_some() {
        IndexOperation::Create
    } else {
        IndexOperation::List
    };
    if let Err(error) = require_index_admin(key, operation) {
        return detail_response(403, &error.to_string());
    }
    let Some(db) = database else {
        return detail_response(500, CommonProxyErrors::DbNotConnectedError.as_str());
    };
    if let Some(input) = request {
        return match create(db, &input, key_identity(key).user_id).await {
            Ok(Some(row)) => Json(row).into_response(),
            Ok(None) => detail_response(400, &format!("Index {} already exists", input.index_name)),
            Err(_error) => internal_error(),
        };
    }
    match db.indexes().await {
        Ok(data) => Json(IndexListResponse {
            object: IndexListObject::List,
            data,
        })
        .into_response(),
        Err(_error) => internal_error(),
    }
}

async fn create(
    db: &PostgresVectorDatabase,
    input: &IndexCreateRequest,
    owner: Option<&str>,
) -> Result<Option<LiteLlmManagedVectorStoreIndex>, TableError> {
    let repo = PrismaTableRepository::new(
        Some(db.client()),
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
    let id = Uuid::new_v4().to_string();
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
