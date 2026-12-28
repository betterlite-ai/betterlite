use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};

use crate::api::responses_create::error::{BridgeError, CreateError};

const NO_MESSAGES: &str = "Unable to create messages for completion request. Original request: previous_response_id=resp_missing";

#[test]
fn bridge_error_class_passes_through() {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds");
    let context = ErrorContext {
        message: NO_MESSAGES.to_owned(),
        model: Some(String::from("claude-3-haiku-20240307")),
        provider: Some(String::from("anthropic")),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    };
    let raised = ErrorClass::BadRequest(Box::new(ResponseDetails::with_status(context, None)));
    let error = CreateError::Bridge(BridgeError {
        message: String::from("unable to create messages for the completion request"),
        class: Some(raised.clone()),
    });

    let class = error.error_class("anthropic", "claude-3-haiku-20240307", &redactor);
    assert_eq!(class, raised);
    assert_eq!(class.metadata().status_code, 400);

    let failure = error.sdk_failure("anthropic", "claude-3-haiku-20240307", &redactor);
    assert_eq!((failure.class, failure.status), ("BadRequestError", 400));
    assert_eq!(failure.message, NO_MESSAGES);
}

#[test]
fn bridge_error_without_class_dispatches_its_text() {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds");
    let error = CreateError::Bridge(BridgeError {
        message: String::from("the chat bridge could not encode the request"),
        class: None,
    });

    let class = error.error_class("openai", "gpt-4o", &redactor);
    let ErrorClass::ApiConnection(context) = &class else {
        panic!("a bridge error without a class dispatches its text as a raw exception");
    };
    assert!(
        context
            .message
            .contains("the chat bridge could not encode the request")
    );

    let failure = error.sdk_failure("openai", "gpt-4o", &redactor);
    assert_eq!((failure.class, failure.status), ("APIConnectionError", 500));
}
