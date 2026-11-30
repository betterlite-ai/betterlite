#![cfg(test)]

use super::chat_failure;
use betterlite_core::operation::chat::ChatFailure;
use betterlite_openai::chat::execution::ChatError;
use betterlite_provider::operation::OperationError;

// LiteLLMUnknownProvider is a BadRequestError, so the port keeps it a route error to render 400
#[test]
fn an_unknown_provider_stays_a_route_error() {
    let mapped = chat_failure(OperationError::UnknownProvider {
        provider: String::from("voyage"),
    });
    assert!(matches!(
        mapped,
        ChatFailure::Route(ChatError::UnknownProvider { provider }) if provider == "voyage"
    ));
}
