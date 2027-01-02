use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_state::LoggingState;

use super::support::{fixture, started_logging};

fn replacement() -> LoggingState {
    let second = started_logging(&mut fixture());
    let mut state = Arc::try_unwrap(second.state).unwrap().into_inner().unwrap();
    state.litellm_call_id = "second".to_owned();
    state
}

#[test]
fn swap_returns_the_original() {
    let handle = started_logging(&mut fixture());
    let old = handle.replace_state(replacement()).unwrap();
    assert_eq!(old.litellm_call_id, "call-1");
    assert_eq!(handle.state.lock().unwrap().litellm_call_id, "second");
}

#[test]
fn poisoned_lock_is_an_error() {
    let handle = started_logging(&mut fixture());
    catch_unwind(AssertUnwindSafe(|| {
        let _held = handle.state.lock().unwrap();
        panic!("poison the logging slot");
    }))
    .unwrap_err();
    let error = handle.replace_state(replacement()).unwrap_err();
    assert!(matches!(error, ErrorClass::Unclassified(_)));
}
