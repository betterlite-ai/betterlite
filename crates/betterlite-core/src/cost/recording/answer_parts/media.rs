use betterlite_models::cost_usage::transcription::TranscriptionUsage;
use betterlite_models::decisions::Json;
use betterlite_models::image_cost::usage::ImageUsageDetails;
use betterlite_models::image_cost::{ImageBilling, ImageUsageView};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use selfie::Selfie;
use selfie::refs::RefType;

use super::{AnswerPartsError, field_as, object, tools};
use crate::cost::prepare::{RerankUnits, ResponseView, TypedResponse};
use crate::cost::recording::identity::amount;
use crate::cost::special::request::{HiddenDuration, TranscriptionDuration};
use crate::cost::usage::BillingUsage;

pub(super) fn image(fields: &IndexMap<String, Json>) -> Result<ImageBilling, AnswerPartsError> {
    let image_count = match fields.get("data") {
        None | Some(Json::Null) => 0,
        Some(Json::List(items)) => i64::try_from(items.len())?,
        Some(Json::Text(_) | Json::Number(_) | Json::Bool(_) | Json::Object(_)) => {
            return Err(AnswerPartsError::Field { field: "data" });
        }
    };
    Ok(ImageBilling {
        image_count,
        size: field_as(fields, "size")?,
        quality: field_as(fields, "quality")?,
        usage: object(fields, "usage")?.map(image_usage).transpose()?,
    })
}

fn image_usage(usage: &IndexMap<String, Json>) -> Result<ImageUsageView, AnswerPartsError> {
    if usage.contains_key("prompt_tokens") || usage.contains_key("completion_tokens") {
        return Ok(ImageUsageView::Chat(tools::usage(usage)?.cost));
    }
    Ok(ImageUsageView::Image(ImageUsageDetails {
        input_tokens: field_as(usage, "input_tokens")?,
        output_tokens: field_as(usage, "output_tokens")?,
        total_tokens: field_as(usage, "total_tokens")?,
        input_tokens_details: field_as(usage, "input_tokens_details")?,
        completion_tokens_details: field_as(usage, "completion_tokens_details")?,
        output_tokens_details: field_as(usage, "output_tokens_details")?,
    }))
}

pub(super) fn duration(
    fields: &IndexMap<String, Json>,
) -> Result<TranscriptionDuration, AnswerPartsError> {
    let key = "audio_transcription_duration";
    let hidden = match object(fields, "_hidden_params")?.and_then(|params| params.get(key)) {
        None => HiddenDuration::Missing,
        Some(Json::Null) => HiddenDuration::Null,
        Some(value) => {
            HiddenDuration::Seconds(amount(value).ok_or(AnswerPartsError::Field { field: key })?)
        }
    };
    Ok(TranscriptionDuration {
        hidden,
        response_duration: field_as::<Decimal>(fields, "duration")?,
    })
}

// CompletionArgs borrows a view which itself borrows the decoded transcription usage.
pub(super) struct Transcript;

impl<'usage> RefType<'usage> for Transcript {
    type Ref = ResponseView<'usage>;
}

pub(super) type TranscriptView<'answer> =
    Selfie<'answer, Box<(TranscriptionUsage, &'answer TypedResponse<'answer>)>, Transcript>;

pub(super) fn transcript<'answer>(
    fields: &IndexMap<String, Json>,
    response: &'answer ResponseView<'answer>,
) -> Result<Option<TranscriptView<'answer>>, AnswerPartsError> {
    let ResponseView::Typed(typed) = response else {
        return Ok(None);
    };
    let kind = object(fields, "usage")?.and_then(|usage| usage.get("type"));
    if !matches!(kind, Some(Json::Text(name)) if matches!(name.as_str(), "tokens" | "duration")) {
        return Ok(None);
    }
    let usage = field_as::<TranscriptionUsage>(fields, "usage")?
        .ok_or(AnswerPartsError::Field { field: "usage" })?;
    let owner = Box::pin((usage, typed));
    Ok(Some(TranscriptView::new(owner, |(decoded, original)| {
        ResponseView::Typed(TypedResponse {
            kind: original.kind,
            model: original.model,
            usage: BillingUsage::Transcription(decoded),
            service_tier: original.service_tier,
            hidden_params: original.hidden_params,
        })
    })))
}

pub(super) fn rerank(fields: &IndexMap<String, Json>) -> Result<RerankUnits, AnswerPartsError> {
    let billed = object(fields, "meta")?
        .map(|meta| object(meta, "billed_units"))
        .transpose()?
        .flatten();
    let empty = IndexMap::new();
    let units = billed.unwrap_or(&empty);
    Ok(RerankUnits {
        search_units: field_as(units, "search_units")?,
        total_tokens: field_as(units, "total_tokens")?,
    })
}
