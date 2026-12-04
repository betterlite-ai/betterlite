use super::super::step::{RoundStep, SuppliedToolRound};
use super::{added, build, created_frame, lifecycle, message, stream, text};

#[tokio::test]
async fn advance_without_a_collected_round_ends_quietly() {
    let mut built = build("{}", None, Vec::new(), "[]");
    let step = built
        .round
        .advance(SuppliedToolRound {
            results: Vec::new(),
            pending_mcp_call_items: Vec::new(),
            follow_up: None,
            failure: None,
        })
        .await
        .expect("a quiet advance");
    assert!(matches!(step, RoundStep::Finished));
    assert!(!built.round.error_event_emitted);
}

#[tokio::test]
async fn the_initial_phase_caches_the_first_response_id() {
    let base = stream(vec![
        lifecycle("response.created", "resp_early", Vec::new()),
        added(0, message("msg_1")),
        lifecycle("response.created", "resp_late", Vec::new()),
    ]);
    let mut built = build("{}", Some(base), Vec::new(), "[]");
    assert_eq!(created_frame(&mut built).await, Some(text("resp_early")));
    let _ = built
        .round
        .next_step()
        .await
        .expect("the item is forwarded");
    assert_eq!(created_frame(&mut built).await, Some(text("resp_early")));
    assert!(
        built
            .log
            .messages()
            .contains(&String::from("Cached response ID: resp_early"))
    );
}
