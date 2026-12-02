use axum::response::Response;
use betterlite_core::api::file_provider_read::target::{FileListing, ReadAnswer};
use betterlite_core::api::file_read_route::{FileMetadata, ListedResponse, built_page};
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::{Failure, Flow};
use crate::api::file_read_route::errors;
use crate::api::file_read_route::ports::{FileReadFailure, FileReply, Operation, ReadCall};
use crate::api::file_read_route::request;
use crate::api::fine_tuning_reply;
use crate::pre_call::failure::PreCallFailure;

pub(super) fn refused_pre_call(failure: PreCallFailure) -> FileReadFailure {
    match failure {
        PreCallFailure::Proxy(exception) => FileReadFailure::Proxy(exception),
        PreCallFailure::RateLimited(limited) => {
            FileReadFailure::Proxy(Box::new(errors::rate_limited_exception(&limited)))
        }
        PreCallFailure::Http { status, detail } => FileReadFailure::Http {
            status,
            detail: detail
                .as_str()
                .map_or_else(|| detail.to_string(), str::to_owned),
        },
    }
}

pub(super) fn credentials_provider(credentials: &JsonObject) -> Result<String, FileReadFailure> {
    match credentials.get("custom_llm_provider") {
        Some(Json::Text(name)) => Ok(name.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => Err(FileReadFailure::Raised(String::from(
            "'custom_llm_provider'",
        ))),
    }
}

pub(super) async fn read<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    operation: Operation,
    file_id: String,
    purpose: Option<String>,
    provider: &str,
    trusted: Option<TrustedCredentials>,
) -> Result<Option<FileReply>, FileReadFailure>
where
    Catalog: Send + Sync,
    Grants: Send + Sync,
{
    let call = ReadCall {
        operation,
        file_id,
        purpose,
        kwargs: request::read_kwargs(&flow.data, provider),
        trusted,
    };
    flow.state.sdk.read(&call).await
}

pub(super) fn listed_response(answer: &ReadAnswer) -> ListedResponse {
    match answer {
        ReadAnswer::File(file) => ListedResponse::File(FileMetadata::from(file.as_ref())),
        ReadAnswer::Listing(FileListing::Files(files)) => ListedResponse::Built(built_page(files)),
        ReadAnswer::Listing(FileListing::Page(page)) => {
            ListedResponse::Passed(page.as_ref().clone())
        }
    }
}

pub(super) fn routed_debug(operation: Operation, model: &str, original_file_id: Option<&str>) {
    match operation {
        Operation::Retrieve => match original_file_id.filter(|original| !original.is_empty()) {
            Some(original) => {
                tracing::debug!(
                    "Retrieved file using model: {}, original_id: {}",
                    model,
                    original
                );
            }
            None => tracing::debug!("Retrieved file using model: {}", model),
        },
        Operation::List => tracing::debug!("Listed files using model: {}", model),
    }
}

pub(super) async fn fail<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    error: FileReadFailure,
) -> Response
where
    Catalog: Send + Sync,
    Grants: Send + Sync,
{
    flow.state.hooks.failure(&flow.data, &error).await;
    let message = match &error {
        FileReadFailure::Status(status) => status.message.clone(),
        FileReadFailure::Http { detail, .. } => detail.clone(),
        FileReadFailure::Proxy(exception) => exception.message.clone(),
        FileReadFailure::Raised(text) => text.clone(),
    };
    tracing::error!(
        "litellm.proxy.proxy_server.{}(): Exception occ{}ured - {}",
        flow.operation.function(),
        "",
        message
    );
    tracing::debug!("{:?}", error);
    fine_tuning_reply::exception_response(&errors::exception(&error, flow.operation))
}

pub(super) async fn refuse<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    failure: Failure,
) -> Response
where
    Catalog: Send + Sync,
    Grants: Send + Sync,
{
    match failure {
        Failure::Response(response) => *response,
        Failure::Refused(error) => fail(flow, error).await,
    }
}
