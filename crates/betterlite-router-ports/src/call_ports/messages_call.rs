use super::{MessagesDispatchResult, MessagesDispatcher};
use crate::completion_ports::error_classes::context;
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_core::api::messages_context_clear::error::ContextManagementError;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::{
    IS_ASYNC_KEY, MessagesNativeCallInput, MessagesNativeCallResult,
};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_error::error::details::{
    ApiDetails, BudgetExceededDetails, GuardrailDetails, MidStreamFallbackDetails, MidStreamStatus,
    RateLimitDetails, ResponseDetails, SchemaValidationDetails, TimeoutDetails, TimeoutStatus,
};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_models::decisions::Json;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_generic::ports::{MessagesCall, MessagesCallAnswer, MessagesLog};
use rust_decimal::Decimal;
use std::{collections::BTreeMap, sync::Arc};
// LiteLLM's polyfill error, which the server's chat bridge names for a context_management edit it refuses
pub const CONTEXT_CLASS: &str = "AnthropicContextManagementError";
const NONE_ANSWER: &str = "the anthropic messages call answered with no response";
const MCP_UNBUILT: &str = "the litellm_proxy MCP gateway expansion is not built yet";
const RESPONSES_UNBUILT: &str = "the responses API bridge for anthropic messages is not built yet";
pub struct MessagesCallAdapter {
    pub source: Arc<dyn RouterSource>,
    pub dispatcher: Arc<dyn MessagesDispatcher>,
}
macro_rules! response_error {
    ($class:ident, $code:literal, $ctx:expr, $status:expr) => {
        ErrorClass::$class(Box::new(ResponseDetails::<$code>::with_status(
            $ctx, $status,
        )))
    };
}
fn schema_error(model: Option<String>, provider: Option<String>) -> ErrorClass {
    ErrorClass::JsonSchemaValidation(Box::new(SchemaValidationDetails {
        model: model.unwrap_or_default(),
        provider: provider.unwrap_or_default(),
        raw_response: String::new(),
        schema: String::new(),
    }))
}
fn failure_context(failure: &MessagesFailure, redactor: &Redactor) -> ErrorContext {
    context(
        redactor.redact_string(&failure.message),
        failure.model.as_deref(),
        failure.provider.as_deref(),
    )
}
#[derive(Clone, Copy)]
enum ExtraKind {
    Budget,
    Schema,
    Guardrail,
    MidStream,
}
#[derive(Clone, Copy)]
enum FailureKind {
    Authentication,
    NotFound,
    PermissionDenied,
    BadRequest,
    Unprocessable,
    ContextWindow,
    ContentPolicy,
    Unavailable,
    BadGateway,
    Internal,
    Connection,
    Validation,
    Unsupported,
    Timeout,
    RateLimit,
    Api,
    Extra(ExtraKind),
    ContextManagement,
    Unknown,
}
fn failure_kind(class: &str) -> FailureKind {
    match class {
        "AuthenticationError" => FailureKind::Authentication,
        "NotFoundError" => FailureKind::NotFound,
        "PermissionDeniedError" => FailureKind::PermissionDenied,
        "BadRequestError" => FailureKind::BadRequest,
        "UnprocessableEntityError" => FailureKind::Unprocessable,
        "ContextWindowExceededError" => FailureKind::ContextWindow,
        "ContentPolicyViolationError" => FailureKind::ContentPolicy,
        "ServiceUnavailableError" => FailureKind::Unavailable,
        "BadGatewayError" => FailureKind::BadGateway,
        "InternalServerError" => FailureKind::Internal,
        "APIConnectionError" => FailureKind::Connection,
        "APIResponseValidationError" => FailureKind::Validation,
        "UnsupportedParamsError" => FailureKind::Unsupported,
        "Timeout" => FailureKind::Timeout,
        "RateLimitError" => FailureKind::RateLimit,
        "APIError" => FailureKind::Api,
        "BudgetExceededError" => FailureKind::Extra(ExtraKind::Budget),
        "JSONSchemaValidationError" => FailureKind::Extra(ExtraKind::Schema),
        "GuardrailRaisedException" => FailureKind::Extra(ExtraKind::Guardrail),
        "MidStreamFallbackError" => FailureKind::Extra(ExtraKind::MidStream),
        CONTEXT_CLASS => FailureKind::ContextManagement,
        _ => FailureKind::Unknown,
    }
}
fn timeout_class(ctx: ErrorContext, status: Option<u16>) -> ErrorClass {
    ErrorClass::Timeout(Box::new(TimeoutDetails {
        context: ctx,
        original_status: TimeoutStatus(status.unwrap_or(408_u16)),
    }))
}
fn rate_limit_class(ctx: ErrorContext) -> ErrorClass {
    ErrorClass::RateLimit(Box::new(RateLimitDetails {
        context: ctx,
        category: RateLimitCategory::VendorRateLimit,
        dimension: None,
        headers: BTreeMap::new(),
    }))
}
fn api_class(ctx: ErrorContext, status: Option<u16>) -> ErrorClass {
    ErrorClass::Api(Box::new(ApiDetails {
        context: ctx,
        status: status.unwrap_or(500_u16),
    }))
}
// the polyfill raises a 400 for an edit it refuses and a 500 when it fails, and the router reads only that status
fn context_class(ctx: ErrorContext, status: Option<u16>) -> ErrorClass {
    if status == Some(400_u16) {
        return response_error!(BadRequest, 400, ctx, status);
    }
    ErrorClass::InternalServer(Box::new(ctx))
}
fn extra_class(
    failure: &MessagesFailure,
    kind: ExtraKind,
    ctx: ErrorContext,
    status: Option<u16>,
) -> ErrorClass {
    match kind {
        ExtraKind::Budget => ErrorClass::BudgetExceeded(Box::new(BudgetExceededDetails {
            current_cost: Decimal::ZERO,
            max_budget: Decimal::ZERO,
            message: Some(ctx.message),
            provider: failure.provider.clone().unwrap_or_default(),
            entity_type: None,
            entity_id: None,
            status_code: status.unwrap_or(422_u16),
        })),
        ExtraKind::Schema => schema_error(failure.model.clone(), failure.provider.clone()),
        ExtraKind::Guardrail => ErrorClass::GuardrailRaised(Box::new(GuardrailDetails {
            guardrail_name: None,
            message: ctx.message,
            status_code: status.unwrap_or(400_u16),
            blocked_content: false,
        })),
        ExtraKind::MidStream => ErrorClass::MidStreamFallback(Box::new(MidStreamFallbackDetails {
            context: ctx,
            original_status: MidStreamStatus(status.unwrap_or(503_u16)),
            generated_content: String::new(),
            is_pre_first_chunk: false,
        })),
    }
}
fn failure_class(failure: &MessagesFailure, redactor: &Redactor) -> ErrorClass {
    let ctx = failure_context(failure, redactor);
    let status = failure.status;
    let class_kind = failure_kind(&failure.class);
    match class_kind {
        FailureKind::Authentication => response_error!(Authentication, 401, ctx, status),
        FailureKind::NotFound => response_error!(NotFound, 404, ctx, status),
        FailureKind::PermissionDenied => response_error!(PermissionDenied, 403, ctx, status),
        FailureKind::BadRequest => response_error!(BadRequest, 400, ctx, status),
        FailureKind::Unprocessable => response_error!(UnprocessableEntity, 422, ctx, status),
        FailureKind::ContextWindow => response_error!(ContextWindowExceeded, 400, ctx, status),
        FailureKind::ContentPolicy => response_error!(ContentPolicyViolation, 400, ctx, status),
        FailureKind::Unavailable => ErrorClass::ServiceUnavailable(Box::new(ctx)),
        FailureKind::BadGateway => ErrorClass::BadGateway(Box::new(ctx)),
        FailureKind::Internal => ErrorClass::InternalServer(Box::new(ctx)),
        FailureKind::Connection => ErrorClass::ApiConnection(Box::new(ctx)),
        FailureKind::Validation => ErrorClass::ApiResponseValidation(Box::new(ctx)),
        FailureKind::Unsupported => ErrorClass::UnsupportedParams(Box::new(ctx)),
        FailureKind::Timeout => timeout_class(ctx, status),
        FailureKind::RateLimit => rate_limit_class(ctx),
        FailureKind::Api => api_class(ctx, status),
        FailureKind::Extra(kind) => extra_class(failure, kind, ctx, status),
        FailureKind::ContextManagement => context_class(ctx, status),
        FailureKind::Unknown => ErrorClass::Unclassified(Box::new(ctx)),
    }
}
// the router raises the polyfill error unchanged, so it rides beside its class for the route to answer as raised
fn call_failure(failure: &MessagesFailure, redactor: &Redactor) -> GenericError {
    let class = failure_class(failure, redactor);
    if failure.class == CONTEXT_CLASS
        && let Some(status) = failure.status
    {
        let error = ContextManagementError {
            status_code: status,
            message: failure.message.clone(),
        };
        return GenericError::from(FailureCause::Context { class, error });
    }
    GenericError::from(class)
}
async fn answer(
    dispatcher: &dyn MessagesDispatcher,
    dispatch: MessagesDispatchResult,
) -> Result<MessagesCallAnswer, GenericError> {
    let MessagesDispatchResult { result, source } = dispatch;
    let answer = match result {
        MessagesNativeCallResult::Mock(message) => {
            let wire =
                serde_json::to_string(&message).map_err(|error| plain_error(&error.to_string()))?;
            let body = serde_json::from_str::<Json>(&wire)
                .map_err(|error| plain_error(&error.to_string()))?;
            MessagesEntryResult::Response(body)
        }
        MessagesNativeCallResult::Native(entry) => match *entry {
            MessagesEntryResult::Response(body) => MessagesEntryResult::Response(body),
            MessagesEntryResult::Stream(stream) => MessagesEntryResult::Stream(stream),
            MessagesEntryResult::None => return Err(GenericError::from(plain_error(NONE_ANSWER))),
        },
        MessagesNativeCallResult::Mcp(_) => {
            return Err(GenericError::from(plain_error(MCP_UNBUILT)));
        }
        MessagesNativeCallResult::Responses(_) => {
            return Err(GenericError::from(plain_error(RESPONSES_UNBUILT)));
        }
        MessagesNativeCallResult::Chat(call) => {
            return dispatcher
                .chat(*call)
                .await
                .map_err(|failure| call_failure(&failure, dispatcher.redactor()));
        }
    };
    Ok(MessagesCallAnswer { answer, source })
}
#[async_trait]
impl MessagesCall for MessagesCallAdapter {
    fn bind_logging(&self, log: MessagesLog) -> Result<Arc<dyn MessagesCall>, GenericError> {
        let dispatcher = self
            .dispatcher
            .bind_logging(log)
            .map_err(|failure| call_failure(&failure, self.dispatcher.redactor()))?;
        Ok(Arc::new(Self {
            source: Arc::clone(&self.source),
            dispatcher,
        }))
    }

    async fn call(
        &self,
        input: MessagesNativeCallInput,
    ) -> Result<MessagesCallAnswer, GenericError> {
        let _router = self.source.current()?;
        let mut forwarded = input.forwarded;
        forwarded.shift_remove(IS_ASYNC_KEY);
        let dispatch_input = MessagesDispatchInput {
            request: Some(input.request),
            settings: input.settings,
            forwarded,
        };
        let dispatch_result = self
            .dispatcher
            .dispatch(dispatch_input)
            .await
            .map_err(|failure| call_failure(&failure, self.dispatcher.redactor()))?;
        answer(self.dispatcher.as_ref(), dispatch_result).await
    }
}
