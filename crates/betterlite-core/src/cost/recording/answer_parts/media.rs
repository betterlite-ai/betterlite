use betterlite_models::cost_usage::transcription::TranscriptionUsage;
use betterlite_models::decisions::Json;
use betterlite_models::image_cost::usage::ImageUsageDetails;
use betterlite_models::image_cost::{ImageBilling, ImageUsageView};
use betterlite_openai::api::rerank_contracts::records::RerankResponseMeta;
use indexmap::IndexMap;
use selfie::Selfie;
use selfie::refs::RefType;

use super::{AnswerParts, AnswerPartsError, field_as, object, tools};
use crate::cost::prepare::{RerankUnits, ResponseView, TypedResponse};
use crate::cost::recording::identity::{amount, object_value};
use crate::cost::special::request::{HiddenDuration, TranscriptionDuration};
use crate::cost::usage::{BillingUsage, ResponseKind};

pub(super) fn image(fields: &IndexMap<String, Json>) -> Result<ImageBilling, AnswerPartsError> {
    let images: &[Json] = match fields.get("data") {
        None | Some(Json::Null) => &[],
        Some(Json::List(items)) => items.as_slice(),
        Some(Json::Text(_) | Json::Number(_) | Json::Bool(_) | Json::Object(_)) => {
            return Err(AnswerPartsError::Field { field: "data" });
        }
    };
    let usage = match object(fields, "usage")? {
        None => None,
        Some(record)
            if record.contains_key("prompt_tokens") || record.contains_key("completion_tokens") =>
        {
            let logged = tools::logged_usage(ResponseKind::Image, record)?;
            Some(ImageUsageView::Chat(
                tools::tool_usage_from_log(logged)?.cost,
            ))
        }
        Some(record) => Some(ImageUsageView::Image(ImageUsageDetails {
            input_tokens: field_as(record, "input_tokens")?,
            output_tokens: field_as(record, "output_tokens")?,
            total_tokens: field_as(record, "total_tokens")?,
            input_tokens_details: field_as(record, "input_tokens_details")?,
            completion_tokens_details: field_as(record, "completion_tokens_details")?,
            output_tokens_details: field_as(record, "output_tokens_details")?,
        })),
    };
    Ok(ImageBilling {
        image_count: i64::try_from(images.len())?,
        provider_specific_fields: images
            .iter()
            .map(|item| {
                object_value(item)
                    .and_then(|image| image.get("provider_specific_fields"))
                    .and_then(object_value)
                    .cloned()
            })
            .collect(),
        size: field_as(fields, "size")?,
        quality: field_as(fields, "quality")?,
        usage,
    })
}

// CompletionArgs borrows a view which itself borrows the decoded transcription usage.
pub(super) struct Transcript;

impl<'usage> RefType<'usage> for Transcript {
    type Ref = ResponseView<'usage>;
}

pub(super) type TranscriptView<'answer> =
    Selfie<'answer, Box<(TranscriptionUsage, &'answer TypedResponse<'answer>)>, Transcript>;

pub(super) fn read_transcription<'answer>(
    parts: &mut AnswerParts<'answer>,
    fields: &IndexMap<String, Json>,
    response: &'answer ResponseView<'answer>,
) -> Result<(), AnswerPartsError> {
    let key = "audio_transcription_duration";
    let hidden = match object(fields, "_hidden_params")?.and_then(|params| params.get(key)) {
        None => HiddenDuration::Missing,
        Some(Json::Null) => HiddenDuration::Null,
        Some(value) => {
            HiddenDuration::Seconds(amount(value).ok_or(AnswerPartsError::Field { field: key })?)
        }
    };
    parts.transcription = TranscriptionDuration {
        hidden,
        response_duration: field_as(fields, "duration")?,
    };
    let ResponseView::Typed(typed) = response else {
        return Ok(());
    };
    let kind = object(fields, "usage")?.and_then(|usage| usage.get("type"));
    if matches!(kind, Some(Json::Text(name)) if matches!(name.as_str(), "tokens" | "duration")) {
        let usage = field_as::<TranscriptionUsage>(fields, "usage")?
            .ok_or(AnswerPartsError::Field { field: "usage" })?;
        let owner = Box::pin((usage, typed));
        parts.transcript = Some(TranscriptView::new(owner, |(decoded, original)| {
            ResponseView::Typed(TypedResponse {
                kind: original.kind,
                model: original.model,
                usage: BillingUsage::Transcription(decoded),
                service_tier: original.service_tier,
                hidden_params: original.hidden_params,
            })
        }));
    }
    Ok(())
}

pub(super) fn rerank(meta: Option<RerankResponseMeta>) -> RerankUnits {
    let units = meta
        .and_then(|record| record.billed_units.flatten())
        .unwrap_or_default();
    RerankUnits {
        search_units: units.search_units.flatten(),
        total_tokens: units.total_tokens.flatten(),
    }
}
