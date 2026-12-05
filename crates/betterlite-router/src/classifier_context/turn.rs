use crate::classifier_message_text::asks::ClassifierMessage;
use crate::classifier_message_text::error::ClassifierTextError;
use crate::classifier_message_text::markers::MarkerPair;

use super::settings::ContextSettings;

pub const TRUNCATION_MARKER: &str = "...";
pub const MIN_QUOTED_TURN_CHARS: usize = 120;
const HEAD_FRACTION_NUMERATOR: usize = 3;
const HEAD_FRACTION_DENOMINATOR: usize = 10;
// the depth signal only reads this many turns to tell a conversation from a single turn
const DEPTH_SIGNAL_TURNS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnRole {
    User,
    Assistant,
}

impl TurnRole {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

// one eligible turn of the classifier context, with harness reminder blocks already stripped
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextTurn {
    pub role: TurnRole,
    pub text: String,
}

// _truncate: cap the text at limit characters, keeping its head and its tail around an elision marker
#[must_use]
pub fn truncate(text: &str, limit: usize) -> String {
    let length = text.chars().count();
    if length <= limit {
        return text.to_owned();
    }
    let head = limit
        .saturating_mul(HEAD_FRACTION_NUMERATOR)
        .saturating_div(HEAD_FRACTION_DENOMINATOR);
    let tail = limit.saturating_sub(head);
    let tail_start = length.saturating_sub(tail);
    let mut truncated: String = text.chars().take(head).collect();
    truncated.push_str(TRUNCATION_MARKER);
    truncated.extend(text.chars().skip(tail_start));
    truncated
}

// _iter_context_turns_newest_first: every eligible turn, newest first
pub fn context_turns_newest_first<T>(
    messages: &[T],
    include_assistant: bool,
    markers: &[MarkerPair<'_>],
) -> Result<Vec<ContextTurn>, ClassifierTextError>
where
    T: ClassifierMessage,
{
    scan_turns(
        messages,
        include_assistant,
        markers,
        messages.len(),
        |_text| false,
    )
}

// the payload's depth signal: more than one eligible turn exists, whatever their text
pub fn has_prior_conversation<T>(
    messages: &[T],
    include_assistant: bool,
    markers: &[MarkerPair<'_>],
) -> Result<bool, ClassifierTextError>
where
    T: ClassifierMessage,
{
    let turns = scan_turns(
        messages,
        include_assistant,
        markers,
        DEPTH_SIGNAL_TURNS,
        |_text| false,
    )?;
    Ok(turns.len() > 1)
}

// _turns_within_budget: the newest-first turns that fit budget_chars whole, plus one truncated boundary turn
#[must_use]
pub fn turns_within_budget(turns: &[ContextTurn], budget_chars: usize) -> Vec<ContextTurn> {
    let mut spent = 0_usize;
    let mut last_spent = 0_usize;
    let mut fitting = 0_usize;
    for turn in turns {
        spent = spent.saturating_add(turn.text.chars().count());
        if spent > budget_chars {
            break;
        }
        last_spent = spent;
        fitting = fitting.saturating_add(1);
    }
    let remaining = budget_chars.saturating_sub(last_spent);
    let cut_to = remaining.saturating_sub(TRUNCATION_MARKER.chars().count());
    let mut bounded: Vec<ContextTurn> = turns.iter().take(fitting).cloned().collect();
    if fitting == turns.len() || cut_to < MIN_QUOTED_TURN_CHARS {
        return bounded;
    }
    if let Some(boundary) = turns.get(fitting) {
        bounded.push(ContextTurn {
            role: boundary.role,
            text: truncate(&boundary.text, cut_to),
        });
    }
    bounded
}

// _extract_prior_turns: up to window_size turns other than current_ask, oldest first
pub fn prior_turns<T>(
    messages: &[T],
    current_ask: Option<&str>,
    settings: &ContextSettings,
    markers: &[MarkerPair<'_>],
) -> Result<Vec<ContextTurn>, ClassifierTextError>
where
    T: ClassifierMessage,
{
    let mut prior = scan_turns(
        messages,
        settings.include_assistant_turns,
        markers,
        settings.window_size,
        |text| Some(text) == current_ask,
    )?;
    if let Some(limit) = settings.per_turn_chars {
        for turn in &mut prior {
            turn.text = truncate(&turn.text, limit);
        }
    }
    let mut bounded = turns_within_budget(&prior, settings.budget_chars);
    bounded.reverse();
    Ok(bounded)
}

// the generator plus islice the Python helpers share: stop scanning as soon as limit turns were collected
fn scan_turns<T, F>(
    messages: &[T],
    include_assistant: bool,
    markers: &[MarkerPair<'_>],
    limit: usize,
    skip: F,
) -> Result<Vec<ContextTurn>, ClassifierTextError>
where
    T: ClassifierMessage,
    F: Fn(&str) -> bool,
{
    let mut turns: Vec<ContextTurn> = Vec::new();
    if limit == 0 {
        return Ok(turns);
    }
    for message in messages.iter().rev() {
        let Some(role) = message.classifier_role() else {
            continue;
        };
        let Some(role) = turn_role(role, include_assistant) else {
            continue;
        };
        let text = message.human_text(markers)?;
        if text.is_empty() || skip(&text) {
            continue;
        }
        turns.push(ContextTurn { role, text });
        if turns.len() >= limit {
            break;
        }
    }
    Ok(turns)
}

fn turn_role(role: &str, include_assistant: bool) -> Option<TurnRole> {
    if role == TurnRole::User.as_str() {
        return Some(TurnRole::User);
    }
    if include_assistant && role == TurnRole::Assistant.as_str() {
        return Some(TurnRole::Assistant);
    }
    None
}
