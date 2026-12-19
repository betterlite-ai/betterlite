use betterlite_openai::chat::Role;

use crate::classifier_context::turn::{
    TRUNCATION_MARKER, TurnRole, prior_turns, turns_within_budget,
};
use crate::classifier_message_text::markers::DEFAULT_REMINDER_MARKERS;

use super::{bounds, message, turn};

// the fitting count is zero here, so only the separate boundary branch quotes the turn
pub(super) fn assert_budget_quotes_the_only_turn_truncated() {
    let turns = vec![turn(TurnRole::User, &"a".repeat(300))];
    let bounded = turns_within_budget(&turns, 200);
    let head = "a".repeat(59);
    let tail = "a".repeat(138);
    assert_eq!(
        bounded,
        vec![turn(
            TurnRole::User,
            &format!("{head}{TRUNCATION_MARKER}{tail}")
        )]
    );
    assert_eq!(bounded[0].text.chars().count(), 200);
}

// both clamped turns fit whole, so the bound is read after the per-turn clamp
pub(super) fn assert_per_turn_clamp_precedes_the_budget() {
    let older = "a".repeat(30);
    let newer = "b".repeat(60);
    let messages = [message(Role::User, &older), message(Role::User, &newer)];
    let bounded = prior_turns(
        &messages,
        Some("current"),
        &bounds(3, 50, Some(20), false),
        DEFAULT_REMINDER_MARKERS,
    )
    .unwrap();
    let clamped_older = format!("{}{TRUNCATION_MARKER}{}", "a".repeat(6), "a".repeat(14));
    let clamped_newer = format!("{}{TRUNCATION_MARKER}{}", "b".repeat(6), "b".repeat(14));
    assert_eq!(
        bounded,
        vec![
            turn(TurnRole::User, &clamped_older),
            turn(TurnRole::User, &clamped_newer),
        ]
    );
    assert_eq!(bounded[0].text.chars().count(), 23);
    assert_eq!(bounded[1].text.chars().count(), 23);
}
