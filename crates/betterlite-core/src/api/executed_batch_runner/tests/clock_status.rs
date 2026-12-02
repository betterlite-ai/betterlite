#![cfg(test)]

use rstest::rstest;

use crate::api::executed_batch_input::transition::BatchStatus as TransitionStatus;
use crate::api::executed_batch_runner::ports::{IdSource, RandomIds, RunnerClock, SystemClock};
use crate::api::executed_batch_runner::records::set_status_at;
use crate::api::executed_batch_runner::tests::support::batch_object;
use betterlite_openai::batches::records::BatchStatus;

#[test]
fn system_clock_and_random_ids_supply_live_values() {
    let clock = SystemClock::new();
    let wall = clock.wall_time();
    assert!(wall.whole_seconds > 1_700_000_000);
    assert!(clock.utc_now().timestamp() > 1_700_000_000);
    std::thread::sleep(std::time::Duration::from_millis(5));
    let monotonic = clock.monotonic_seconds();
    assert!(monotonic > 0.0);
    assert!(monotonic < 1.0);
    let id = RandomIds.next_hex();
    assert_eq!(id.len(), 32);
    assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
}

#[rstest]
#[case::in_progress(TransitionStatus::InProgress)]
#[case::finalizing(TransitionStatus::Finalizing)]
#[case::completed(TransitionStatus::Completed)]
#[case::failed(TransitionStatus::Failed)]
#[case::cancelling(TransitionStatus::Cancelling)]
#[case::cancelled(TransitionStatus::Cancelled)]
#[case::expired(TransitionStatus::Expired)]
fn updates_status_timestamps_and_optional_fields(#[case] status: TransitionStatus) {
    let mut batch = batch_object("litellm_batch_update", BatchStatus::InProgress);
    set_status_at(&mut batch, status, 123);
    let timestamp = match status {
        TransitionStatus::InProgress => batch.in_progress_at,
        TransitionStatus::Finalizing => batch.finalizing_at,
        TransitionStatus::Completed => batch.completed_at,
        TransitionStatus::Failed => batch.failed_at,
        TransitionStatus::Cancelling => batch.cancelling_at,
        TransitionStatus::Cancelled => batch.cancelled_at,
        TransitionStatus::Expired => batch.expired_at,
    };
    assert_eq!(timestamp, Some(123));
}
