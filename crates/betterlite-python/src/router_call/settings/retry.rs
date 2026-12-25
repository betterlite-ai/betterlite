use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::retry_policy::policy::RetryPolicy;

use super::super::convert::{ConvertError, FieldValue as _, IntegerValue, ObjectValue, field};

// RetryPolicy(**retry_policy): pydantic ignores a key the model does not declare.
pub(super) fn retry_policy(fields: &JsonObject) -> Result<Option<RetryPolicy>, ConvertError> {
    let Some(raw) = field::<ObjectValue>(fields, "retry_policy")? else {
        return Ok(None);
    };
    let mut policy = RetryPolicy::default();
    for (key, value) in raw {
        let slot = match key.as_str() {
            "BadRequestErrorRetries" => &mut policy.bad_request,
            "AuthenticationErrorRetries" => &mut policy.authentication,
            "TimeoutErrorRetries" => &mut policy.timeout,
            "RateLimitErrorRetries" => &mut policy.rate_limit,
            "ContentPolicyViolationErrorRetries" => &mut policy.content_policy,
            "InternalServerErrorRetries" => &mut policy.internal_server,
            "ServiceUnavailableErrorRetries" => &mut policy.service_unavailable,
            "NotFoundErrorRetries" => &mut policy.not_found,
            "DefaultRetries" => &mut policy.fallback,
            _ => continue,
        };
        if !matches!(value, Json::Null) {
            *slot = Some(IntegerValue::parse(&value).ok_or_else(|| {
                ConvertError::Settings(format!("the retry_policy.{key} value must be an integer"))
            })?);
        }
    }
    Ok(Some(policy))
}
