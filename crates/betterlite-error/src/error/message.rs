use super::ErrorClass;

impl ErrorClass {
    // an exception keeps the message it was raised with when a router re-raises it; a schema error builds its message from the response it validated
    pub fn set_message(&mut self, message: String) {
        match self {
            Self::Authentication(details) => details.message = message,
            Self::NotFound(details) => details.message = message,
            Self::PermissionDenied(details) => details.message = message,
            Self::UnprocessableEntity(details) => details.message = message,
            Self::BadRequest(details)
            | Self::ContextWindowExceeded(details)
            | Self::ContentPolicyViolation(details) => details.message = message,
            Self::GuardrailRaised(details) => details.message = message,
            Self::Timeout(details) => details.context.message = message,
            Self::RateLimit(details) => details.context.message = message,
            Self::Api(details) => details.context.message = message,
            Self::MidStreamFallback(details) => details.context.message = message,
            Self::ServiceUnavailable(context)
            | Self::BadGateway(context)
            | Self::InternalServer(context)
            | Self::ApiConnection(context)
            | Self::ApiResponseValidation(context)
            | Self::UnsupportedParams(context)
            | Self::Unclassified(context) => context.message = message,
            Self::BudgetExceeded(details) => details.message = Some(message),
            Self::JsonSchemaValidation(_) => {}
        }
    }
}
