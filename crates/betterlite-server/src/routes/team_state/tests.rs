#![cfg(test)]

use betterlite_server_management::team_state::error::TeamStateError;

use crate::management_effects::data::ManagementData;
use crate::management_effects::fixtures::harness::{Harness, actor_auth, parent_span};
use crate::management_effects::fixtures::journal::Effect;

use super::wrap;

// LiteLLM's wrapper sends the alert, then the success span, then evicts the updated team
#[tokio::test]
async fn wrapper_evicts_after_alert_and_span() {
    let harness = Harness::default();
    let auth = actor_auth();
    let parent = parent_span();
    let data = ManagementData::UpdateTeam("team-a");
    let result: Result<(), TeamStateError> = wrap(
        harness.deps(),
        Some(&auth),
        Some(&parent),
        "block_team",
        Some(&data),
        async { Ok::<(), TeamStateError>(()) },
    )
    .await;
    result.unwrap();
    assert_eq!(
        harness.events.entries(),
        vec![
            Effect::Alert,
            Effect::SuccessSpan,
            Effect::Delete("team-a".to_owned()),
        ]
    );
}
