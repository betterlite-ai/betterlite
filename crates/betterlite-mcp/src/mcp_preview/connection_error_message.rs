mod tests;
mod traversal;

use std::error::Error;
use std::time::Duration;

use uuid::Uuid;

use self::traversal::{causes, is_cancelled, is_read_timeout};
use super::known_connection_error_message::known_connection_error_message;
use super::{Cancelled, ErrorResponse};
use crate::client::cleanup::failure::Failure;

#[must_use]
pub fn connection_error_message(
    error: &(dyn Error + 'static),
    url: Option<&str>,
    timeout: Duration,
    reference: Uuid,
) -> String {
    tracing::error!(reference = %reference.simple(), "MCP connection test failed");
    causes(error)
        .find_map(|cause| known_connection_error_message(cause, url, timeout))
        .unwrap_or_else(|| unknown_message(reference))
}

pub(super) fn describe_failure<Source>(
    failure: &Failure<Source>,
    url: Option<&str>,
    timeouts: (Duration, Duration),
    reference: Uuid,
) -> Result<ErrorResponse, Cancelled>
where
    Source: Error + 'static,
{
    let mut pending = vec![failure];
    let mut errors = Vec::new();
    while let Some(node) = pending.pop() {
        match node {
            Failure::Cancelled => return Err(Cancelled),
            Failure::Group(children) => pending.extend(children.iter().rev()),
            Failure::Error(source) => errors.extend(causes(source.as_ref())),
        }
    }
    if errors.iter().any(|cause| is_cancelled(*cause)) {
        return Err(Cancelled);
    }
    let (listing, client) = timeouts;
    let effective = if errors.iter().any(|cause| is_read_timeout(*cause)) {
        listing.min(client)
    } else {
        listing
    };
    tracing::error!(reference = %reference.simple(), "MCP connection test failed");
    let message = errors
        .into_iter()
        .find_map(|cause| known_connection_error_message(cause, url, effective))
        .unwrap_or_else(|| unknown_message(reference));
    Ok(ErrorResponse::from(message))
}

fn unknown_message(reference: Uuid) -> String {
    format!(
        "An unexpected error occurred while testing the MCP connection. Retry; if it persists, share reference {} with your gateway administrator.",
        reference.simple(),
    )
}
