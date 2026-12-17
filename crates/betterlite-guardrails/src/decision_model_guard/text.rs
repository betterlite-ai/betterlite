use std::borrow::Cow;
use std::iter;
use std::num::NonZeroUsize;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use indexmap::IndexSet;

use crate::guardrail_base::inputs::GuardrailApiInputs;

fn tool_text(call: &GuardrailValue) -> Option<String> {
    let GuardrailValue::Object(fields) = call else {
        return None;
    };
    let GuardrailValue::Object(function) = fields.get("function")? else {
        return None;
    };
    let GuardrailValue::Text(arguments) = function.get("arguments")? else {
        return None;
    };
    if arguments.trim().is_empty() {
        return None;
    }
    let name = if let Some(GuardrailValue::Text(name)) = function.get("name") {
        name.as_str()
    } else {
        ""
    };
    Some(format!("{name}({arguments})"))
}

pub(super) fn screen_texts(inputs: &GuardrailApiInputs) -> Vec<Cow<'_, str>> {
    let plain = inputs
        .texts
        .iter()
        .flatten()
        .filter(|text| !text.trim().is_empty())
        .map(|text| Cow::Borrowed(text.as_str()));
    let assistant = inputs
        .structured_messages
        .iter()
        .flatten()
        .filter(|message| message.role == "assistant")
        .filter_map(|message| {
            if let Some(GuardrailValue::Array(calls)) = message.extra.get("tool_calls") {
                Some(calls)
            } else {
                None
            }
        })
        .flatten();
    let tools: IndexSet<_> = inputs
        .tool_calls
        .iter()
        .flatten()
        .chain(assistant)
        .filter_map(tool_text)
        .collect();
    plain.chain(tools.into_iter().map(Cow::Owned)).collect()
}

pub(super) fn chunks(text: &str, limit: NonZeroUsize) -> impl Iterator<Item = &str> {
    let width = limit.get();
    let overlap = width.checked_div(4).unwrap_or_default().min(2000);
    let step = width.saturating_sub(overlap);
    let mut remaining = Some(text);
    iter::from_fn(move || {
        let tail = remaining.take()?;
        let Some((end, _)) = tail.char_indices().nth(width) else {
            return Some(tail);
        };
        let (start, _) = tail.char_indices().nth(step)?;
        remaining = tail.get(start..);
        tail.get(..end)
    })
}
