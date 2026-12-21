use std::collections::BTreeMap;
use std::sync::Arc;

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
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_completion::types::RouterError;
use betterlite_sdk::router_generic::ports::{
    MessagesCall, MessagesCallAnswer, MessagesStreamSource,
};
use rust_decimal::Decimal;

use super::MessagesDispatcher;
use crate::router_source::RouterSource;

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

fn class_context(failure: &MessagesFailure) -> ErrorContext {
    ErrorContext {
        message: failure.message.clone(),
        model: failure.model.clone(),
        provider: failure.provider.clone(),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }
}

fn client_class(name: &str, context: &ErrorContext, status: Option<u16>) -> Option<ErrorClass> {
    let class =
        match name {
            "AuthenticationError" => ErrorClass::Authentication(Box::new(
                ResponseDetails::<401>::with_status(context.clone(), status),
            )),
            "NotFoundError" => ErrorClass::NotFound(Box::new(ResponseDetails::<404>::with_status(
                context.clone(),
                status,
            ))),
            "PermissionDeniedError" => ErrorClass::PermissionDenied(Box::new(
                ResponseDetails::<403>::with_status(context.clone(), status),
            )),
            "BadRequestError" => ErrorClass::BadRequest(Box::new(
                ResponseDetails::<400>::with_status(context.clone(), status),
            )),
            "UnprocessableEntityError" => ErrorClass::UnprocessableEntity(Box::new(
                ResponseDetails::<422>::with_status(context.clone(), status),
            )),
            "ContextWindowExceededError" => ErrorClass::ContextWindowExceeded(Box::new(
                ResponseDetails::<400>::with_status(context.clone(), status),
            )),
            "ContentPolicyViolationError" => ErrorClass::ContentPolicyViolation(Box::new(
                ResponseDetails::<400>::with_status(context.clone(), status),
            )),
            _ => return None,
        };
    Some(class)
}

fn service_class(name: &str, context: &ErrorContext) -> Option<ErrorClass> {
    match name {
        "ServiceUnavailableError" => {
            Some(ErrorClass::ServiceUnavailable(Box::new(context.clone())))
        }
        "BadGatewayError" => Some(ErrorClass::BadGateway(Box::new(context.clone()))),
        "InternalServerError" => Some(ErrorClass::InternalServer(Box::new(context.clone()))),
        "APIConnectionError" => Some(ErrorClass::ApiConnection(Box::new(context.clone()))),
        "APIResponseValidationError" => {
            Some(ErrorClass::ApiResponseValidation(Box::new(context.clone())))
        }
        "UnsupportedParamsError" => Some(ErrorClass::UnsupportedParams(Box::new(context.clone()))),
        _ => None,
    }
}

fn typed_class(class: &str, failure: &MessagesFailure, context: ErrorContext) -> ErrorClass {
    match class {
        "Timeout" => ErrorClass::Timeout(Box::new(TimeoutDetails {
            context,
            original_status: TimeoutStatus(failure.status.unwrap_or(408_u16)),
        })),
        "RateLimitError" => ErrorClass::RateLimit(Box::new(RateLimitDetails {
            context,
            category: RateLimitCategory::VendorRateLimit,
            dimension: None,
            headers: BTreeMap::new(),
        })),
        "BudgetExceededError" => ErrorClass::BudgetExceeded(Box::new(BudgetExceededDetails {
            current_cost: Decimal::ZERO,
            max_budget: Decimal::ZERO,
            message: Some(failure.message.clone()),
            provider: failure.provider.clone().unwrap_or_default(),
            entity_type: None,
            entity_id: None,
            status_code: failure.status.unwrap_or(422_u16),
        })),
        "APIError" => ErrorClass::Api(Box::new(ApiDetails {
            context,
            status: failure.status.unwrap_or(500_u16),
        })),
        "JSONSchemaValidationError" => {
            ErrorClass::JsonSchemaValidation(Box::new(SchemaValidationDetails {
                model: failure.model.clone().unwrap_or_default(),
                provider: failure.provider.clone().unwrap_or_default(),
                raw_response: String::new(),
                schema: String::new(),
            }))
        }
        "GuardrailRaisedException" => ErrorClass::GuardrailRaised(Box::new(GuardrailDetails {
            guardrail_name: None,
            message: failure.message.clone(),
            status_code: failure.status.unwrap_or(400_u16),
            blocked_content: false,
        })),
        "MidStreamFallbackError" => {
            ErrorClass::MidStreamFallback(Box::new(MidStreamFallbackDetails {
                context,
                original_status: MidStreamStatus(failure.status.unwrap_or(503_u16)),
                generated_content: String::new(),
                is_pre_first_chunk: false,
            }))
        }
        _ => ErrorClass::Unclassified(Box::new(context)),
    }
}

fn failure_class(failure: MessagesFailure) -> ErrorClass {
    let context = class_context(&failure);
    if let Some(class) = client_class(&failure.class, &context, failure.status) {
        return class;
    }
    if let Some(class) = service_class(&failure.class, &context) {
        return class;
    }
    typed_class(&failure.class, &failure, context)
}

#[async_trait]
impl MessagesCall for MessagesCallAdapter {
    async fn call(&self, input: MessagesNativeCallInput) -> Result<MessagesCallAnswer, ErrorClass> {
        self.source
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
            .map_err(failure_class)?;
        let answer = match result {
            MessagesNativeCallResult::Mock(message) => {
                let encoded = serde_json::to_string(&message)
                    .map_err(|error| plain_error(&error.to_string()))?;
                let body = serde_json::from_str::<Json>(&encoded)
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
