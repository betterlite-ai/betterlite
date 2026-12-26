use futures_util::future::try_join_all;

use super::protect::{self, Content};
use super::wire::Verdict;
use super::{PromptSecurity, blocked};
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_base::inputs::GuardrailApiInputs;
use crate::prompt_security_files::wire::Action;

fn reject_blocks(verdicts: &[Verdict]) -> Result<(), GuardrailFailure> {
    let mut blocks = verdicts
        .iter()
        .filter(|verdict| verdict.action == Some(Action::Block))
        .peekable();
    if blocks.peek().is_none() {
        return Ok(());
    }
    let violations: Vec<_> = blocks
        .flat_map(|verdict| verdict.violations.iter().flatten())
        .cloned()
        .collect();
    Err(blocked(&violations))
}

pub(super) async fn scan(
    guard: &PromptSecurity,
    mut inputs: GuardrailApiInputs,
    alias: Option<&str>,
) -> Result<GuardrailApiInputs, GuardrailFailure> {
    let Some(texts) = inputs.texts.as_mut().filter(|rows| !rows.is_empty()) else {
        return Ok(inputs);
    };
    let verdicts = try_join_all(
        texts
            .iter()
            .map(|text| protect::post(guard, Content::Response(text), alias)),
    )
    .await?;
    reject_blocks(&verdicts)?;
    let mut holdback = Vec::with_capacity(texts.len());
    for (text, verdict) in texts.iter_mut().zip(verdicts) {
        if verdict.action == Some(Action::Modify)
            && let Some(replacement) = verdict.modified_text
        {
            *text = replacement;
        }
        holdback.push(i64::try_from(text.chars().count()).unwrap_or(i64::MAX));
    }
    inputs.stream_holdback_chars = Some(holdback);
    Ok(inputs)
}
