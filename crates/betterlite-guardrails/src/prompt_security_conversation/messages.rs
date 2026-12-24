use betterlite_config::sections::guardrail_identity::item::GuardrailValue;

use super::protect::{self, Content};
use super::{PromptSecurity, Slots, blocked};
use crate::generic_guardrail_contracts::GuardrailMessage;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_base::inputs::GuardrailApiInputs;
use crate::guardrail_message_scope::Object;
use crate::prompt_security_files::error::FileSanitizationError;
use crate::prompt_security_files::messages::{process_message_files, process_standalone_images};
use crate::prompt_security_files::wire::Action;

pub(super) fn is_sent(role: &str, check_tool_results: bool) -> bool {
    match role {
        "user" | "system" | "assistant" => true,
        _ => check_tool_results,
    }
}

fn messages(inputs: &GuardrailApiInputs) -> Vec<GuardrailValue> {
    let rows = inputs.structured_messages.as_deref().unwrap_or_default();
    if rows.is_empty() {
        return inputs
            .texts
            .iter()
            .flatten()
            .map(|text| {
                GuardrailValue::Object(Object::from([
                    ("role".to_owned(), GuardrailValue::Text("user".to_owned())),
                    ("content".to_owned(), GuardrailValue::Text(text.clone())),
                ]))
            })
            .collect();
    }
    rows.iter()
        .map(|row| {
            let mut fields = row.extra.clone();
            fields.insert("role".to_owned(), GuardrailValue::Text(row.role.clone()));
            GuardrailValue::Object(fields)
        })
        .collect()
}

pub(super) fn filter_roles(
    mut rows: Vec<GuardrailValue>,
    check_tool_results: bool,
) -> Vec<GuardrailValue> {
    let original = rows.len();
    let mut affected = 0_usize;
    rows.retain_mut(|message| {
        let GuardrailValue::Object(fields) = message else {
            return false;
        };
        let role = match fields.get("role") {
            Some(GuardrailValue::Text(name)) => name.as_str(),
            _ => "",
        };
        if is_sent(role, false) {
            return true;
        }
        affected = affected.saturating_add(1);
        if check_tool_results {
            tracing::debug!(
                "Prompt Security Guardrail: Transformed message from role '{role}' to 'other'"
            );
            fields.insert("role".to_owned(), GuardrailValue::Text("other".to_owned()));
        } else {
            tracing::debug!("Prompt Security Guardrail: Filtered message with role '{role}'");
        }
        check_tool_results
    });
    if affected != 0 {
        if check_tool_results {
            tracing::debug!(
                "Prompt Security Guardrail: Transformed {affected} tool/function messages to 'other' role"
            );
        } else {
            tracing::debug!(
                "Prompt Security Guardrail: Filtered {affected} messages ({original} -> {} messages)",
                rows.len()
            );
        }
    }
    rows
}

fn rewrite(
    rows: &[GuardrailMessage],
    texts: &[Vec<String>],
    slots: &Slots,
    check_tool_results: bool,
) -> Option<Vec<GuardrailMessage>> {
    if texts.is_empty() {
        return None;
    }
    let mut rewritten = rows.to_vec();
    let mut sent = rewritten
        .iter_mut()
        .filter(|row| is_sent(&row.role, check_tool_results));
    for replacements in texts {
        let row = sent.next()?;
        row.extra = (slots.replace)(&row.extra, replacements)?;
    }
    if sent.next().is_some() {
        return None;
    }
    Some(rewritten)
}

fn patch(guard: &PromptSecurity, inputs: &mut GuardrailApiInputs, modified: &[Object]) {
    let texts: Vec<Vec<String>> = modified
        .iter()
        .map(|row| {
            (guard.slots.read)(row)
                .into_iter()
                .map(str::to_owned)
                .collect()
        })
        .collect();
    if let Some(rows) = &inputs.structured_messages
        && let Some(updated) = rewrite(rows, &texts, &guard.slots, guard.check_tool_results)
    {
        inputs.structured_messages = Some(updated);
    }
    let flat: Vec<_> = texts.into_iter().flatten().collect();
    if !flat.is_empty() {
        inputs.texts = Some(flat);
    }
}

fn file_failure(error: &FileSanitizationError) -> GuardrailFailure {
    GuardrailFailure::Http {
        status: error.status_code().as_u16(),
        detail: error.to_string(),
    }
}

pub(super) async fn scan(
    guard: &PromptSecurity,
    mut inputs: GuardrailApiInputs,
    alias: Option<&str>,
) -> Result<GuardrailApiInputs, GuardrailFailure> {
    let sanitized = process_message_files(&guard.files, messages(&inputs), alias)
        .await
        .map_err(|error| file_failure(&error))?;
    if let Some(images) = &inputs.images {
        process_standalone_images(&guard.files, images, alias)
            .await
            .map_err(|error| file_failure(&error))?;
    }
    let filtered = filter_roles(sanitized, guard.check_tool_results);
    if filtered.is_empty() {
        tracing::debug!("Prompt Security Guardrail: No messages to check after filtering");
        return Ok(inputs);
    }
    let verdict = protect::post(guard, Content::Messages(&filtered), alias).await?;
    match verdict.action {
        Some(Action::Block) => {
            return Err(blocked(verdict.violations.as_deref().unwrap_or_default()));
        }
        Some(Action::Modify) => patch(
            guard,
            &mut inputs,
            verdict.modified_messages.as_deref().unwrap_or_default(),
        ),
        None | Some(Action::Allow | Action::Unrecognized) => {}
    }
    Ok(inputs)
}
