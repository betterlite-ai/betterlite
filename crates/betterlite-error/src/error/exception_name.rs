use super::ErrorClass;

impl ErrorClass {
    // type(e).__name__ of the exception exception_type() raises for each family it can classify
    #[must_use]
    pub const fn exception_name(&self) -> &'static str {
        match self {
            Self::Authentication(_) => "AuthenticationError",
            Self::NotFound(_) => "NotFoundError",
            Self::PermissionDenied(_) => "PermissionDeniedError",
            Self::BadRequest(_) => "BadRequestError",
            Self::UnprocessableEntity(_) => "UnprocessableEntityError",
            Self::Timeout(_) => "Timeout",
            Self::RateLimit(_) => "RateLimitError",
            Self::BudgetExceeded(_) => "BudgetExceededError",
            Self::ContextWindowExceeded(_) => "ContextWindowExceededError",
            Self::ContentPolicyViolation(_) => "ContentPolicyViolationError",
            Self::ServiceUnavailable(_) => "ServiceUnavailableError",
            Self::BadGateway(_) => "BadGatewayError",
            Self::InternalServer(_) => "InternalServerError",
            Self::Api(_) | Self::Unclassified(_) => "APIError",
            Self::ApiConnection(_) => "APIConnectionError",
            Self::ApiResponseValidation(_) => "APIResponseValidationError",
            Self::JsonSchemaValidation(_) => "JSONSchemaValidationError",
            Self::UnsupportedParams(_) => "UnsupportedParamsError",
            Self::GuardrailRaised(_) => "GuardrailRaisedException",
            Self::MidStreamFallback(_) => "MidStreamFallbackError",
        }
    }
}
