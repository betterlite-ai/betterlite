use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json as Reply;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header, request::Parts};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::request_body_safety::{RequestBodySafety, is_request_body_safe};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_input_content::is_truthy;
use betterlite_core::rag::ingest_request::error::IngestRequestError;
use betterlite_core::rag::ingest_request::{
    IngestBody, IngestRequest, ParsedIngestRequest, parse_rag_ingest_request,
};
use betterlite_core::rag::ingestion::upload::FileData;
use betterlite_core::rag::store_authorization::options::{
    ingest_provider_error, merge_ingest_options,
};
use betterlite_core::rag::upload_security::{
    EicarTestMalwareScanner, MAX_UPLOAD_SIZE_BYTES, RejectionReason,
};
use betterlite_error::envelope::DetailBody;
use betterlite_error::error::class_message;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use betterlite_rag::rag_ingest_entry::entry::IngestCall;
use serde::Serialize;

use super::{RagRoutes, caller, failed, rejection};
use crate::api::request_intake::IntakeCaller;
use crate::api::vector_management_boundaries::redaction::redact_litellm_params;
use crate::api::vector_search_routes::registry::registration;
use crate::auth::request_body_safety::CoreMetadata;
use crate::rag_ingest_store::entry::{IngestedFile, UploadedFileInfo};
use crate::rag_ingest_store::store::SaveCall;
use crate::request_form::decode_request_form;

const VIEW_ONLY: &str = "internal_user_viewer role can only ingest files to an existing vector store. Provide 'vector_store_id' in ingest_options.vector_store.";

pub(super) async fn rag_ingest(
    State(state): State<Arc<RagRoutes>>,
    intake: IntakeCaller,
    parts: Parts,
    body: Bytes,
) -> Response {
    let result = async {
        let key = caller(&parts)?;
        let parsed = state.decode(&parts, &body)?;
        state.ingest(parsed, &key, &intake).await
    }
    .await;
    result.unwrap_or_else(|response| *response)
}

impl RagRoutes {
    fn decode(&self, parts: &Parts, bytes: &[u8]) -> Result<ParsedIngestRequest, Box<Response>> {
        let content = parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let headers = BTreeMap::from([("content-type".to_owned(), content.to_owned())]);
        let form;
        let json;
        let body = if content.contains("multipart/form-data") {
            form = decode_request_form(bytes, content.as_bytes(), &self.limits())
                .map_err(|error| rejection(StatusCode::BAD_REQUEST, error))?;
            IngestBody::Multipart(&form)
        } else {
            json = self.body(parts, bytes)?;
            IngestBody::Json(&json)
        };
        parse_rag_ingest_request(
            &IngestRequest {
                headers: &headers,
                body,
            },
            MAX_UPLOAD_SIZE_BYTES,
            &EicarTestMalwareScanner,
            self.server.executor.next_id,
        )
        .map_err(parse_error)
    }

    async fn merge(
        &self,
        options: &mut Object,
        key: &UserAPIKeyAuth,
    ) -> Result<bool, Box<Response>> {
        let record = options
            .get("vector_store")
            .and_then(JsonValue::as_object)
            .ok_or_else(|| {
                rejection(
                    StatusCode::BAD_REQUEST,
                    "ingest_options.vector_store must be an object",
                )
            })?;
        let id = record.get("vector_store_id");
        if key_identity(key).user_role == Some(UserRole::InternalUserViewer) && !is_truthy(id) {
            return Err(rejection(StatusCode::FORBIDDEN, VIEW_ONLY));
        }
        let resolved = self
            .authorize(&JsonValue::Object(options.clone()), key)
            .await?;
        self.check_store(record)?;
        let managed = id
            .and_then(JsonValue::as_str)
            .and_then(|name| resolved.as_ref().get(name));
        let merged = merge_ingest_options(record, managed, registration)
            .map_err(|error| failed("Ingest", error))?;
        if let Some(message) = ingest_provider_error(merged.as_ref()) {
            return Err(rejection(StatusCode::BAD_REQUEST, message));
        }
        options.insert(
            "vector_store".to_owned(),
            JsonValue::Object(merged.as_ref().clone()),
        );
        Ok(managed.is_some())
    }

    fn check_store(&self, record: &Object) -> Result<(), Box<Response>> {
        let slot = &self.server.request_body_safety;
        let body = serde_json::from_value(JsonValue::Object(record.clone()))
            .map_err(|error| rejection(StatusCode::BAD_REQUEST, error))?;
        is_request_body_safe(&RequestBodySafety {
            body: &body,
            model: "",
            grants: slot,
            metadata: &CoreMetadata,
            allowed_hosts: &slot.settings.allowed_hosts,
            max_fallbacks: slot.settings.max_fallbacks,
            allow_client_side_credentials: slot.settings.allow_client_side_credentials,
        })
        .map_err(|error| rejection(StatusCode::BAD_REQUEST, error))
    }

    async fn ingest(
        &self,
        parsed: ParsedIngestRequest,
        key: &UserAPIKeyAuth,
        intake: &IntakeCaller,
    ) -> Result<Response, Box<Response>> {
        let mut options: Object = parsed.ingest_options.into_iter().collect();
        let original: JsonObject = serde_json::from_value(JsonValue::Object(options.clone()))
            .map_err(|error| rejection(StatusCode::BAD_REQUEST, error))?;
        let managed = self.merge(&mut options, key).await?;
        let data = self.prepare("Ingest", intake, key)?;
        let mut call = ingest_call(&original, options, parsed.file_id, parsed.file_url.clone())?;
        call.file_data = parsed.file.map(|doc| FileData {
            filename: doc.safe_filename,
            content: doc.content,
            content_type: doc.content_type,
        });
        let info = call.file_data.as_ref().map(|upload| UploadedFileInfo {
            filename: upload.filename.clone(),
            content_type: upload.content_type.clone(),
            size: u64::try_from(upload.content.len()).unwrap_or(u64::MAX),
        });
        let response = self
            .calls
            .ingest(call, data)
            .await
            .map_err(|error| failed("Ingest", class_message(&error)))?;
        let ingested = IngestedFile {
            file_id: response.file_id.clone(),
            vector_store_id: response.vector_store_id.clone(),
        };
        self.persist(SaveCall {
            ingested: &ingested,
            options: &original,
            auth: &key_identity(key),
            file: info.as_ref(),
            file_url: parsed.file_url.as_deref(),
            store_is_managed: managed,
        })
        .await;
        Ok(Reply(response).into_response())
    }

    async fn persist(&self, call: SaveCall<'_>) {
        let database = self.save.is_some();
        tracing::debug!(
            "RAG Ingest - Checking database save conditions: prisma_client={database}, response=true, response_type=RAGIngestResponse"
        );
        if let Some(store) = &self.save {
            store.save(call).await;
        } else {
            tracing::warn!("Skipping database save: prisma_client=false, response=true");
        }
    }
}

fn ingest_call(
    original: &JsonObject,
    mut options: Object,
    file_id: Option<String>,
    file_url: Option<String>,
) -> Result<IngestCall, Box<Response>> {
    let provider = options
        .get("vector_store")
        .and_then(|store| store.get("custom_llm_provider"))
        .and_then(JsonValue::as_str)
        .unwrap_or("openai");
    tracing::debug!(
        "RAG Ingest - options: {:?}, custom_llm_provider: {provider}",
        redact_litellm_params(&Json::Object(original.clone()), 0, ApiLimits::default())
    );
    // The database consumes this field. The ingestion SDK accepts only the pipeline settings.
    options.remove("litellm_vector_store_params");
    let bytes = serde_json::to_vec(&options).map_err(|error| failed("Ingest", error))?;
    Ok(IngestCall {
        options: serde_json::from_slice(&bytes)
            .map_err(|error| rejection(StatusCode::BAD_REQUEST, error))?,
        file_data: None,
        file: None,
        file_id,
        file_url,
        router: None,
    })
}

#[derive(Serialize)]
struct UploadError {
    error: String,
    reason: &'static str,
}

fn parse_error(error: IngestRequestError) -> Box<Response> {
    let IngestRequestError::UploadRejected { upload } = error else {
        return rejection(StatusCode::BAD_REQUEST, error);
    };
    let reason = match upload.reason {
        RejectionReason::EmptyFile => "empty_file",
        RejectionReason::FileTooLarge => "file_too_large",
        RejectionReason::ArchiveNotAllowed => "archive_not_allowed",
        RejectionReason::ExecutableNotAllowed => "executable_not_allowed",
        RejectionReason::UnsupportedFormat => "unsupported_format",
        RejectionReason::MalwareDetected => "malware_detected",
        RejectionReason::MalwareScanError => "malware_scan_error",
    };
    let body = DetailBody {
        detail: UploadError {
            error: upload.message,
            reason,
        },
    };
    Box::new((StatusCode::BAD_REQUEST, Reply(body)).into_response())
}
