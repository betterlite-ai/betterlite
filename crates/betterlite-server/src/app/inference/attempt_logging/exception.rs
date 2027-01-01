use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::rate_limit::{RateLimitCategory, RateLimitDimension};
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;

// the exception LiteLLM's exception_type raises, with the class's provider, code and rate limit facts and the provider's headers
pub(super) fn exception_facts(
    class: &ErrorClass,
    headers: Option<&ResponseHeaders>,
) -> ExceptionFacts {
    let metadata = class.metadata();
    let mut facts = failure_facts(class_name(class), class_message(class), class_status(class));
    facts.llm_provider = metadata.provider;
    facts.code = metadata.openai_code;
    facts.category = metadata.rate_limit_category.map(|category| {
        match category {
            RateLimitCategory::VendorRateLimit => "vendor_rate_limit",
            RateLimitCategory::VendorBatchRateLimit => "vendor_batch_rate_limit",
            RateLimitCategory::LitellmRateLimit => "litellm_rate_limit",
            RateLimitCategory::LitellmBatchRateLimit => "litellm_batch_rate_limit",
        }
        .to_owned()
    });
    facts.rate_limit_type = metadata.rate_limit_dimension.map(|dimension| {
        match dimension {
            RateLimitDimension::Requests => "requests",
            RateLimitDimension::Tokens => "tokens",
            RateLimitDimension::ConcurrentRequests => "concurrent_requests",
            RateLimitDimension::Budget => "budget",
            RateLimitDimension::MaxIterations => "max_iterations",
        }
        .to_owned()
    });
    facts.litellm_response_headers = headers.map(|provided| provided.0.clone());
    facts
}
