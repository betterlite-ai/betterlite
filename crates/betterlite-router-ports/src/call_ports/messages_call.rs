use super::MessagesDispatcher;
use crate::completion_ports::error_classes::context;
use crate::router_source::RouterSource;
use async_trait::async_trait;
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
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_completion::types::RouterError;
use betterlite_sdk::router_generic::ports::{
    MessagesCall, MessagesCallAnswer, MessagesStreamSource,
};
use rust_decimal::Decimal;
use std::{collections::BTreeMap, sync::Arc};
const NONE_ANSWER: &str = "the anthropic messages call answered with no response";
const MCP_UNBUILT: &str = "the litellm_proxy MCP gateway expansion is not built yet";
const RESPONSES_UNBUILT: &str = "the responses API bridge for anthropic messages is not built yet";
const CHAT_UNBUILT: &str = "the chat completions bridge for anthropic messages is not built yet";
pub struct MessagesCallAdapter {
    pub source: Arc<dyn RouterSource>,
    pub dispatcher: Arc<dyn MessagesDispatcher>,
}
struct NoStreamFacts;
impl MessagesStreamSource for NoStreamFacts {
    fn hidden_params(&self) -> HiddenParams {
        HiddenParams::new()
    }
    fn has_buffered_provider_output(&self) -> bool {
        false
    }
    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }
    fn messages(&self) -> Option<Vec<Json>> {
        None
    }
    fn model(&self) -> Option<String> {
        None
    }
}
fn typed_class(failure: &MessagesFailure, ctx: ErrorContext) -> ErrorClass {
    let status = failure.status;
    match failure.class.as_str() {
        "Timeout" => ErrorClass::Timeout(Box::new(TimeoutDetails {
            context: ctx,
            original_status: TimeoutStatus(status.unwrap_or(408_u16)),
        })),
        "RateLimitError" => ErrorClass::RateLimit(Box::new(RateLimitDetails {
            context: ctx,
            category: RateLimitCategory::VendorRateLimit,
            dimension: None,
            headers: BTreeMap::new(),
        })),
        "APIError" => ErrorClass::Api(Box::new(ApiDetails {
            context: ctx,
            status: status.unwrap_or(500_u16),
        })),
        "BudgetExceededError"
        | "JSONSchemaValidationError"
        | "GuardrailRaisedException"
        | "MidStreamFallbackError" => other_typed(failure, ctx),
        _ => ErrorClass::Unclassified(Box::new(ctx)),
    }
}
fn other_typed(failure: &MessagesFailure, ctx: ErrorContext) -> ErrorClass {
    let status = failure.status;
    if failure.class == "BudgetExceededError" {
        return ErrorClass::BudgetExceeded(Box::new(BudgetExceededDetails {
            current_cost: Decimal::ZERO,
            max_budget: Decimal::ZERO,
            message: Some(ctx.message),
            provider: failure.provider.clone().unwrap_or_default(),
            entity_type: None,
            entity_id: None,
            status_code: status.unwrap_or(422_u16),
        }));
    }
    if failure.class == "JSONSchemaValidationError" {
        return ErrorClass::JsonSchemaValidation(Box::new(SchemaValidationDetails {
            model: failure.model.clone().unwrap_or_default(),
            provider: failure.provider.clone().unwrap_or_default(),
            raw_response: String::new(),
            schema: String::new(),
        }));
    }
    if failure.class == "GuardrailRaisedException" {
        return ErrorClass::GuardrailRaised(Box::new(GuardrailDetails {
            guardrail_name: None,
            message: ctx.message,
            status_code: status.unwrap_or(400_u16),
            blocked_content: false,
        }));
    }
    if failure.class == "MidStreamFallbackError" {
        return ErrorClass::MidStreamFallback(Box::new(MidStreamFallbackDetails {
            context: ctx,
            original_status: MidStreamStatus(status.unwrap_or(503_u16)),
            generated_content: String::new(),
            is_pre_first_chunk: false,
        }));
    }
    ErrorClass::Unclassified(Box::new(ctx))
}
fn failure_class(failure: MessagesFailure, redactor: &Redactor) -> ErrorClass {
    let message = redactor.redact_string(&failure.message);
    let ctx = context(
        message,
        failure.model.as_deref(),
        failure.provider.as_deref(),
    );
    let status = failure.status;
    match failure.class.as_str() {
        "AuthenticationError" => ErrorClass::Authentication(Box::new(
            ResponseDetails::<401>::with_status(ctx.clone(), status),
        )),
        "NotFoundError" => ErrorClass::NotFound(Box::new(ResponseDetails::<404>::with_status(
            ctx.clone(),
            status,
        ))),
        "PermissionDeniedError" => ErrorClass::PermissionDenied(Box::new(
            ResponseDetails::<403>::with_status(ctx.clone(), status),
        )),
        "BadRequestError" => ErrorClass::BadRequest(Box::new(ResponseDetails::<400>::with_status(
            ctx.clone(),
            status,
        ))),
        "UnprocessableEntityError" => {
            ErrorClass::UnprocessableEntity(Box::new(ResponseDetails::<422>::with_status(
                ctx.clone(),
                status,
            )))
        }
        "ContextWindowExceededError" => ErrorClass::ContextWindowExceeded(Box::new(
            ResponseDetails::<400>::with_status(ctx.clone(), status),
        )),
        "ContentPolicyViolationError" => ErrorClass::ContentPolicyViolation(Box::new(
            ResponseDetails::<400>::with_status(ctx.clone(), status),
        )),
        "ServiceUnavailableError" => ErrorClass::ServiceUnavailable(Box::new(ctx.clone())),
        "BadGatewayError" => ErrorClass::BadGateway(Box::new(ctx.clone())),
        "InternalServerError" => ErrorClass::InternalServer(Box::new(ctx.clone())),
        "APIConnectionError" => ErrorClass::ApiConnection(Box::new(ctx.clone())),
        "APIResponseValidationError" => ErrorClass::ApiResponseValidation(Box::new(ctx.clone())),
        "UnsupportedParamsError" => ErrorClass::UnsupportedParams(Box::new(ctx.clone())),
        _ => typed_class(&failure, ctx),
    }
}
#[async_trait]
impl MessagesCall for MessagesCallAdapter {
    async fn call(&self, input: MessagesNativeCallInput) -> Result<MessagesCallAnswer, ErrorClass> {
        let _router = self
            .source
            .current()
            .map_err(|error| RouterError::from(error).class)?;
        let mut forwarded = input.forwarded;
        forwarded.shift_remove(IS_ASYNC_KEY);
        let dispatch = MessagesDispatchInput {
            request: Some(input.request),
            settings: input.settings,
            forwarded,
        };
        let result = self
            .dispatcher
            .dispatch(dispatch)
            .await
            .map_err(|failure| failure_class(failure, self.dispatcher.redactor()))?;
        let answer = match result {
            MessagesNativeCallResult::Mock(message) => {
                let wire = serde_json::to_string(&message)
                    .map_err(|error| plain_error(&error.to_string()))?;
                let body = serde_json::from_str::<Json>(&wire)
                    .map_err(|error| plain_error(&error.to_string()))?;
                MessagesEntryResult::Response(body)
            }
            MessagesNativeCallResult::Native(entry) => match *entry {
                MessagesEntryResult::Response(body) => MessagesEntryResult::Response(body),
                MessagesEntryResult::Stream(stream) => MessagesEntryResult::Stream(stream),
                MessagesEntryResult::None => return Err(plain_error(NONE_ANSWER)),
            },
            MessagesNativeCallResult::Mcp(_) => return Err(plain_error(MCP_UNBUILT)),
            MessagesNativeCallResult::Responses(_) => return Err(plain_error(RESPONSES_UNBUILT)),
            MessagesNativeCallResult::Chat(_) => return Err(plain_error(CHAT_UNBUILT)),
        };
        Ok(MessagesCallAnswer {
            answer,
            source: Arc::new(NoStreamFacts),
        })
    }
}
