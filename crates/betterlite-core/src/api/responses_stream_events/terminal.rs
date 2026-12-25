use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_event_records::records::{
    KnownResponseEvent, ResponsesAPIStreamingResponse,
};
use betterlite_openai::api::responses_objects::ResponseApiUsage;

use crate::api::response_synthetic_events::billing::{
    BilledTerminal, UsageEstimate, billed_terminal_object, billed_terminal_response,
};
use crate::api::response_synthetic_events::estimate::{
    EstimateRequest, UsageTokenization, estimate_usage_safely,
};
use crate::api::response_synthetic_events::stamping::{
    ResponsesCostCalculator, stamp_object_usage_cost, stamp_usage_cost,
};
use crate::api::responses_stream_primitives::state::ResponsesStreamBaseState;

pub struct EstimatedUsage<'estimate, Tokenization> {
    pub tokenization: &'estimate Tokenization,
    pub request: EstimateRequest<'estimate>,
}

#[async_trait]
impl<Tokenization: UsageTokenization> UsageEstimate for EstimatedUsage<'_, Tokenization> {
    async fn estimate(&self) -> Option<ResponseApiUsage> {
        estimate_usage_safely(self.tokenization, &self.request).await
    }
}

// completed and incomplete bill the response, failed only logs it
#[derive(Clone, Copy)]
pub enum Terminal {
    Billed,
    Failed,
}

impl Terminal {
    #[must_use]
    pub fn of(event: &ResponsesAPIStreamingResponse) -> Option<Self> {
        match event {
            ResponsesAPIStreamingResponse::Known(known) => {
                if matches!(known.as_ref(), KnownResponseEvent::ResponseFailed(_)) {
                    return Some(Self::Failed);
                }
                matches!(
                    known.as_ref(),
                    KnownResponseEvent::ResponseCompleted(_)
                        | KnownResponseEvent::ResponseIncomplete(_)
                )
                .then_some(Self::Billed)
            }
            ResponsesAPIStreamingResponse::Generic(record) => match record.r#type.as_str() {
                "response.failed" => Some(Self::Failed),
                "response.completed" | "response.incomplete" => Some(Self::Billed),
                _ => None,
            },
        }
    }
}

pub async fn bill<Estimate, Calculator>(
    event: &mut ResponsesAPIStreamingResponse,
    estimate: Option<&Estimate>,
    calculator: Option<&Calculator>,
) where
    Estimate: UsageEstimate,
    Calculator: ResponsesCostCalculator,
{
    match event {
        ResponsesAPIStreamingResponse::Known(known) => {
            if let KnownResponseEvent::ResponseCompleted(record)
            | KnownResponseEvent::ResponseIncomplete(record) = known.as_mut()
            {
                if let BilledTerminal::Estimated(copy) =
                    billed_terminal_response(&record.response, estimate).await
                {
                    record.response = *copy;
                }
                stamp_usage_cost(&mut record.response, calculator).await;
            }
            if let KnownResponseEvent::ResponseFailed(record) = known.as_mut() {
                stamp_usage_cost(&mut record.response, calculator).await;
            }
        }
        ResponsesAPIStreamingResponse::Generic(record) => {
            let Some(response) = record.extra.get("response") else {
                return;
            };
            let Some(mut billed) = billed_terminal_object(response, estimate).await else {
                return;
            };
            stamp_object_usage_cost(&mut billed, calculator).await;
            record
                .extra
                .insert("response".to_owned(), Json::Object(billed));
        }
    }
}

// A billed terminal without usage gets one estimated from the request and the streamed text.
pub async fn bill_terminal<Tokenization, Calculator>(
    event: &mut ResponsesAPIStreamingResponse,
    kind: Terminal,
    state: &ResponsesStreamBaseState,
    tokenization: Option<&Tokenization>,
    calculator: Option<&Calculator>,
) where
    Tokenization: UsageTokenization,
    Calculator: ResponsesCostCalculator,
{
    let mut generated = state.generated_content.clone();
    generated.push_str(&state.generated_tool_arguments);
    let request = Json::Object(state.request_data.clone());
    let missing = Json::Null;
    let request_input = state.request_data.get("input").unwrap_or(&missing);
    let estimate = if matches!(kind, Terminal::Failed) {
        None
    } else {
        tokenization.map(|tokenizer| EstimatedUsage {
            tokenization: tokenizer,
            request: EstimateRequest {
                model: &state.model,
                request_input,
                responses_api_request: &request,
                generated_text: &generated,
            },
        })
    };
    bill(event, estimate.as_ref(), calculator).await;
}
