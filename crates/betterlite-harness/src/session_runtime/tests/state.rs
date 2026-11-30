use rstest::rstest;
use rust_decimal::Decimal;

use crate::errors::HarnessError;
use crate::session_runtime::endpoint::UsageCounters;
use crate::session_runtime::error::SessionRuntimeError;
use crate::state::STATE_VERSION;
use crate::types::{Capability, Harness, Usage};

use super::support::{EndpointLog, Recording, build, object, result, settings};

#[test]
fn state_before_start_uses_the_saved_id() {
    let recording = Recording::default();
    recording.set_native(Some("handler-id"));
    let endpoints = EndpointLog::default();
    let session = build(
        Harness::DeepAgents,
        &settings(),
        &recording,
        &endpoints,
        Some("saved-id"),
    )
    .unwrap();
    let state = session.state();
    assert_eq!(state.harness, Harness::DeepAgents);
    assert_eq!(state.native_session_id.as_deref(), Some("saved-id"));
    assert_eq!(state.workdir, "/work");
    assert_eq!(state.model.as_deref(), Some("gpt-4o"));
    assert_eq!(state.version, STATE_VERSION);
    assert!(!session.closed);
}

#[tokio::test]
async fn state_while_started_reads_the_handlers_id() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::DeepAgents,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    session.start().await.unwrap();
    recording.set_native(Some("live-id"));
    assert_eq!(
        session.state().native_session_id.as_deref(),
        Some("live-id")
    );
}

#[tokio::test]
async fn state_after_close_keeps_the_id_saved_at_close() {
    let recording = Recording::default();
    recording.set_native(Some("first-id"));
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::DeepAgents,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    session.start().await.unwrap();
    session.close().await;
    recording.set_native(Some("second-id"));
    assert_eq!(
        session.state().native_session_id.as_deref(),
        Some("first-id")
    );
    assert!(session.closed);
}

#[tokio::test]
async fn state_keeps_the_saved_id_when_a_started_handler_reports_none() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::DeepAgents,
        &settings(),
        &recording,
        &endpoints,
        Some("saved-id"),
    )
    .unwrap();
    session.start().await.unwrap();
    assert_eq!(
        session.state().native_session_id.as_deref(),
        Some("saved-id")
    );
}

#[tokio::test]
async fn detach_and_stop_close_the_session_and_return_its_state() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut detached = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    detached.start().await.unwrap();
    let detached_state = detached.detach().await;
    assert_eq!(detached_state.harness, Harness::ClaudeCode);
    assert_eq!(endpoints.stops(), 1);
    assert!(matches!(
        detached.start().await.unwrap_err(),
        SessionRuntimeError::Harness(HarnessError::SessionClosed)
    ));
    let mut stopped = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    stopped.start().await.unwrap();
    let stopped_state = stopped.stop().await;
    assert_eq!(stopped_state.harness, Harness::ClaudeCode);
    assert_eq!(endpoints.opens(), 2);
    assert_eq!(endpoints.stops(), 2);
}

#[tokio::test]
async fn usage_counters_read_the_endpoint_while_one_is_held() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let served = UsageCounters {
        usage: Usage {
            input_tokens: 3,
            output_tokens: 4,
            calls: 1,
        },
        cost: Decimal::new(15, 1),
    };
    endpoints.set_counters(served);
    let mut session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    session.ctx.outcome.usage = Usage {
        input_tokens: 7,
        output_tokens: 8,
        calls: 2,
    };
    session.ctx.outcome.cost = Decimal::new(5, 1);
    assert_eq!(
        session.usage_counters(),
        UsageCounters {
            usage: session.ctx.outcome.usage,
            cost: session.ctx.outcome.cost,
        }
    );
    session.start().await.unwrap();
    assert_eq!(session.usage_counters(), served);
}

#[test]
fn record_cost_and_usage_add_up_every_result() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::DeepAgents,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    session.results.push(result(
        Usage {
            input_tokens: 2,
            output_tokens: 3,
            calls: 1,
        },
        Decimal::new(25, 2),
    ));
    session.results.push(result(
        Usage {
            input_tokens: 5,
            output_tokens: 7,
            calls: 2,
        },
        Decimal::new(50, 2),
    ));
    assert_eq!(session.cost(), Decimal::new(75, 2));
    assert_eq!(
        session.usage().unwrap(),
        Usage {
            input_tokens: 7,
            output_tokens: 10,
            calls: 3,
        }
    );
}

#[rstest]
#[case::input(
    Usage {
        input_tokens: u64::MAX,
        output_tokens: 0,
        calls: 0
    },
    Usage {
        input_tokens: 1,
        output_tokens: 0,
        calls: 0
    }
)]
#[case::output(
    Usage {
        input_tokens: 0,
        output_tokens: u64::MAX,
        calls: 0
    },
    Usage {
        input_tokens: 0,
        output_tokens: 1,
        calls: 0
    }
)]
#[case::calls(
    Usage {
        input_tokens: 0,
        output_tokens: 0,
        calls: u64::MAX
    },
    Usage {
        input_tokens: 0,
        output_tokens: 0,
        calls: 1
    }
)]
#[test]
fn usage_reports_an_overflow(#[case] first: Usage, #[case] second: Usage) {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::DeepAgents,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    session.results.push(result(first, Decimal::ZERO));
    session.results.push(result(second, Decimal::ZERO));
    assert!(matches!(
        session.usage(),
        Err(HarnessError::TokenOverflow { .. })
    ));
}

#[tokio::test]
async fn history_fails_when_the_harness_has_no_history_capability() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    let error = session.history().await.unwrap_err();
    assert!(matches!(
        error,
        SessionRuntimeError::Harness(HarnessError::CapabilityUnsupported {
            harness: Harness::ClaudeCode,
            capability: Capability::History,
        })
    ));
    assert!(recording.calls().is_empty());
}

#[tokio::test]
async fn history_readies_the_session_and_returns_the_handlers_entries() {
    let recording = Recording::default();
    let entry = object("{\"role\": \"user\"}");
    recording.set_history(vec![entry.clone()]);
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::DeepAgents,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    assert_eq!(session.history().await.unwrap(), vec![entry]);
    assert_eq!(recording.calls(), ["start"]);
}

#[test]
fn begin_turn_fails_while_a_turn_runs_and_a_dropped_permit_frees_it() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let session = build(
        Harness::DeepAgents,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    let permit = session.begin_turn().unwrap();
    assert!(matches!(
        session.begin_turn(),
        Err(SessionRuntimeError::TurnRunning)
    ));
    assert_eq!(
        SessionRuntimeError::TurnRunning.to_string(),
        "a turn is already running on this session"
    );
    drop(permit);
    let again = session.begin_turn().unwrap();
    drop(again);
    let _free = session.begin_turn().unwrap();
}
