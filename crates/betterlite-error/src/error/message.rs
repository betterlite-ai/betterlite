use super::ErrorClass;

// an exception keeps the message it was raised with when a router re-raises it; a schema error builds its message from the response it validated
pub fn set_class_message(class: &mut ErrorClass, message: String) {
    match class {
        ErrorClass::Authentication(details) => details.message = message,
        ErrorClass::NotFound(details) => details.message = message,
        ErrorClass::PermissionDenied(details) => details.message = message,
        ErrorClass::UnprocessableEntity(details) => details.message = message,
        ErrorClass::BadRequest(details)
        | ErrorClass::ContextWindowExceeded(details)
        | ErrorClass::ContentPolicyViolation(details) => details.message = message,
        ErrorClass::GuardrailRaised(details) => details.message = message,
        ErrorClass::Timeout(details) => details.context.message = message,
        ErrorClass::RateLimit(details) => details.context.message = message,
        ErrorClass::Api(details) => details.context.message = message,
        ErrorClass::MidStreamFallback(details) => details.context.message = message,
        ErrorClass::ServiceUnavailable(context)
        | ErrorClass::BadGateway(context)
        | ErrorClass::InternalServer(context)
        | ErrorClass::ApiConnection(context)
        | ErrorClass::ApiResponseValidation(context)
        | ErrorClass::UnsupportedParams(context)
        | ErrorClass::Unclassified(context) => context.message = message,
        ErrorClass::BudgetExceeded(details) => details.message = Some(message),
        ErrorClass::JsonSchemaValidation(_) => {}
    }
}
