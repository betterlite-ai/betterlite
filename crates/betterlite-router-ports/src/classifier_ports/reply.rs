use betterlite_models::decisions::Json;
use betterlite_models::price_fields::decimal_lexeme::parse_decimal_lexeme;
use betterlite_router::llm_classifier::call::ClassifierReply;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_completion::types::AsyncAnswer;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use super::error::ClassifierPortError;

const CHAT: &str = "a chat completion";
const RESPONSES: &str = "a Responses body";

// choices[0].message.content, where a null or missing content reads as ""
pub(super) fn chat_reply(answer: AsyncAnswer) -> Result<ClassifierReply, ClassifierPortError> {
    let AsyncAnswer::Response(body) = answer else {
        return Err(ClassifierPortError::Shape(CHAT));
    };
    let Json::Object(fields) = *body else {
        return Err(ClassifierPortError::Shape(CHAT));
    };
    let Some(Json::List(choices)) = fields.get("choices") else {
        return Err(ClassifierPortError::Shape(CHAT));
    };
    let Some(Json::Object(choice)) = choices.first() else {
        return Err(ClassifierPortError::Shape(CHAT));
    };
    let Some(Json::Object(message)) = choice.get("message") else {
        return Err(ClassifierPortError::Shape(CHAT));
    };
    let content = match message.get("content") {
        Some(Json::Text(text)) => text.clone(),
        None | Some(Json::Null) => String::new(),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(ClassifierPortError::Shape(CHAT));
        }
    };
    Ok(ClassifierReply {
        content,
        cost: hidden_cost(&fields),
    })
}

// ResponsesAPIResponse.output_text: every output_text part of every message output, joined in order
pub(super) fn responses_reply(
    outcome: GenericOutcome,
) -> Result<ClassifierReply, ClassifierPortError> {
    let GenericOutcome::Json(Json::Object(fields)) = outcome else {
        return Err(ClassifierPortError::Shape(RESPONSES));
    };
    let Some(Json::List(output)) = fields.get("output") else {
        return Err(ClassifierPortError::Shape(RESPONSES));
    };
    let mut content = String::new();
    for item in output {
        let Json::Object(item_fields) = item else {
            continue;
        };
        let (Some(Json::Text(kind)), Some(Json::List(parts))) =
            (item_fields.get("type"), item_fields.get("content"))
        else {
            continue;
        };
        if kind == "message" {
            push_output_text(parts, &mut content);
        }
    }
    Ok(ClassifierReply {
        content,
        cost: hidden_cost(&fields),
    })
}

fn push_output_text(parts: &[Json], content: &mut String) {
    for part in parts {
        let Json::Object(part_fields) = part else {
            continue;
        };
        let (Some(Json::Text(kind)), Some(Json::Text(text))) =
            (part_fields.get("type"), part_fields.get("text"))
        else {
            continue;
        };
        if kind == "output_text" {
            content.push_str(text);
        }
    }
}

// _response_cost_or_none: a numeric _hidden_params.response_cost, never a bool
fn hidden_cost(fields: &IndexMap<String, Json>) -> Option<Decimal> {
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        return None;
    };
    let Json::Number(cost) = hidden.get("response_cost")? else {
        return None;
    };
    exact_cost(cost.as_str())
}

// Move the point to the last significant digit before Decimal checks the scale.
// Both 1.0e-28 and 10e-29 then have the representable scale of 28.
fn exact_cost(number: &str) -> Option<Decimal> {
    let (coefficient, exponent) = number.split_once(['e', 'E']).unwrap_or((number, "0"));
    let (sign, magnitude) = coefficient
        .strip_prefix('-')
        .map_or(("", coefficient), |rest| ("-", rest));
    let (whole, fraction) = magnitude.split_once('.').unwrap_or((magnitude, ""));
    let digits = format!("{whole}{fraction}");
    let trimmed = digits.trim_end_matches('0');
    if trimmed.is_empty() {
        return Some(Decimal::ZERO);
    }
    let point = i64::try_from(whole.len()).ok()?;
    let end = i64::try_from(trimmed.len()).ok()?;
    let shift = point.checked_sub(end)?;
    let adjusted = exponent.parse::<i64>().ok()?.checked_add(shift)?;
    let significant = trimmed.trim_start_matches('0');
    parse_decimal_lexeme(&format!("{sign}{significant}e{adjusted}")).ok()
}
