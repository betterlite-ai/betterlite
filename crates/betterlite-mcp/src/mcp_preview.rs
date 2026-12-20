pub mod connection_error_message;
pub mod known_connection_error_message;
pub mod prepare;
pub mod record;
mod tests;
pub mod timeouts;
mod token_store;

use std::error::Error;
use std::future::Future;

use serde::Serialize;
use thiserror::Error;
use tokio::time::timeout;
use uuid::Uuid;

use self::connection_error_message::{connection_error_message, describe_failure};
use self::prepare::{Headers, PreparedPreview, prepare_request};
use self::timeouts::Timeouts;
use crate::client::cleanup::failure::Failure;
use crate::credentials::AuthValue;
use crate::server_payload::request::NewMCPServerRequest;

pub const STAGED_AUTH_VALUE_AUTH_TYPES: [&str; 5] =
    ["api_key", "bearer_token", "basic", "authorization", "token"];

pub struct PreviewRequest {
    pub server: NewMCPServerRequest,
    pub mcp_auth_header: Option<AuthValue>,
    pub oauth2_headers: Headers,
    pub raw_headers: Headers,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Outcome<T> {
    Success(T),
    Error(ErrorResponse),
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ErrorResponse {
    pub status: &'static str,
    pub error: bool,
    pub message: String,
}

impl From<String> for ErrorResponse {
    fn from(message: String) -> Self {
        Self {
            status: "error",
            error: true,
            message,
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
#[error("the preview was cancelled")]
pub struct Cancelled;

pub async fn execute_with_mcp_client<Create, Connect, Operation, Run, Client, Output, Source>(
    request: PreviewRequest,
    timeouts: Timeouts,
    reference: Uuid,
    create: Create,
    operation: Operation,
) -> Result<Outcome<Output>, Cancelled>
where
    Create: FnOnce(PreparedPreview) -> Connect,
    Connect: Future<Output = Result<Client, Failure<Source>>>,
    Operation: FnOnce(Client) -> Run,
    Run: Future<Output = Result<Output, Failure<Source>>>,
    Source: Error + 'static,
{
    let url = request.server.url.clone();
    let (prepared, client_timeout) = match prepare_request(request, timeouts) {
        Ok(value) => value,
        Err(error) => {
            return Ok(Outcome::Error(ErrorResponse::from(
                connection_error_message(&error, url.as_deref(), timeouts.listing, reference),
            )));
        }
    };
    let work = async move {
        let client = create(prepared).await?;
        operation(client).await
    };
    let response = match timeout(timeouts.listing, work).await {
        Ok(Ok(value)) => return Ok(Outcome::Success(value)),
        Ok(Err(failure)) => describe_failure(
            &failure,
            url.as_deref(),
            (timeouts.listing, client_timeout),
            reference,
        )?,
        Err(error) => ErrorResponse::from(connection_error_message(
            &error,
            url.as_deref(),
            timeouts.listing,
            reference,
        )),
    };
    Ok(Outcome::Error(response))
}
