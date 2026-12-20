use std::sync::Arc;

use axum::response::Response;

use super::Failure;
use crate::api::file_read_route::errors;
use crate::api::file_read_route::ports::{FileReadFailure, FileReadHooks, Operation};
use crate::api::fine_tuning_reply;
use crate::pre_call::failure::PreCallFailure;
use betterlite_openai::openai_base_config::Object as JsonMap;

pub(in crate::api::file_read_route) fn refused_pre_call(
    failure: PreCallFailure,
) -> FileReadFailure {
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

pub(in crate::api::file_read_route) async fn fail(
    hooks: Arc<dyn FileReadHooks>,
    data: JsonMap,
    operation: Operation,
    error: FileReadFailure,
) -> Response {
    hooks.failure(&data, &error).await;
    let message = match &error {
        FileReadFailure::Status(status) => status.message.clone(),
        FileReadFailure::Http { detail, .. } => detail.clone(),
        FileReadFailure::Proxy(exception) => exception.message.clone(),
        FileReadFailure::Raised(text) => text.clone(),
    };
    tracing::error!(
        "litellm.proxy.proxy_server.{}(): Exception occ{}ured - {}",
        operation.function(),
        "",
        message
    );
    tracing::debug!("{:?}", error);
    fine_tuning_reply::exception_response(&errors::exception(&error, operation))
}

pub(in crate::api::file_read_route) async fn refuse(
    hooks: Arc<dyn FileReadHooks>,
    data: JsonMap,
    operation: Operation,
    failure: Failure,
) -> Response {
    match failure {
        Failure::Response(response) => *response,
        Failure::Refused(error) => fail(hooks, data, operation, error).await,
    }
}
