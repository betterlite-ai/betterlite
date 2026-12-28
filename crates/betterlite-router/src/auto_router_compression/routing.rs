use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::generic_guardrail_contracts::{GuardrailInputType, GuardrailMessage};
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::callback::GuardrailCallback;

use super::Policy;

pub struct Initialized<Guard> {
    pub callback: Arc<GuardrailCallback>,
    pub guard: Arc<Guard>,
}

pub trait ReadThrough: Sync {
    type Guard: GuardrailContract + Send;
    fn initialized(
        &self,
        name: &str,
    ) -> impl Future<Output = Option<Initialized<Self::Guard>>> + Send;
}

fn stats_sink(messages: &[GuardrailMessage], model: Option<&str>) -> Object {
    let rows = messages
        .iter()
        .map(|message| {
            let mut fields = message.extra.clone();
            fields.insert(
                "role".to_owned(),
                GuardrailValue::Text(message.role.clone()),
            );
            GuardrailValue::Object(fields)
        })
        .collect();
    Object::from([
        ("messages".to_owned(), GuardrailValue::Array(rows)),
        (
            "model".to_owned(),
            model.map_or(GuardrailValue::Null, |name| {
                GuardrailValue::Text(name.to_owned())
            }),
        ),
    ])
}

pub async fn messages_for_routing<Lookup>(
    registry: &Lookup,
    policy: Option<&Policy>,
    messages: Option<&[GuardrailMessage]>,
    model: Option<&str>,
) -> Result<Option<Vec<GuardrailMessage>>, GuardrailFailure>
where
    Lookup: ReadThrough,
{
    let Some(name) = policy.and_then(|choice| choice.routing.as_deref()) else {
        return Ok(None);
    };
    let Some(live) = messages.filter(|rows| !rows.is_empty()) else {
        return Ok(None);
    };
    let Some(found) = registry.initialized(name).await else {
        tracing::warn!(
            guardrail = name,
            "routing compression guardrail was not found"
        );
        return Ok(Some(live.to_vec()));
    };
    if !found.callback.is_compression() {
        tracing::warn!(
            guardrail = name,
            "routing guardrail cannot compress messages"
        );
        return Ok(Some(live.to_vec()));
    }
    let inputs = GuardrailApiInputs {
        structured_messages: Some(live.to_vec()),
        texts: None,
        images: None,
        tools: None,
        tool_calls: None,
        model: None,
        stream_holdback_chars: None,
    };
    // Guardrails write savings to request_data. Only the model pass contributes to the request's totals.
    let mut sink = stats_sink(live, model);
    let result = found
        .guard
        .apply_guardrail(inputs, &mut sink, GuardrailInputType::Request, None)
        .await?;
    Ok(Some(
        result.structured_messages.unwrap_or_else(|| live.to_vec()),
    ))
}
