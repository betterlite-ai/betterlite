use chrono::TimeDelta;
use rstest::rstest;

use super::support::{Fixture, NOW, moment};

#[test]
fn a_runner_is_lost_after_180_seconds() {
    let fixture = Fixture::new(&[], None, &[], false);
    let now = moment(NOW);
    assert!(!fixture.lost("in_progress", now - TimeDelta::seconds(179), now));
    assert!(!fixture.lost("in_progress", now - TimeDelta::seconds(180), now));
    assert!(fixture.lost("in_progress", now - TimeDelta::seconds(181), now));
    assert!(fixture.lost("cancelling", now - TimeDelta::seconds(181), now));
}

#[rstest]
#[case::completed("completed")]
#[case::failed("failed")]
#[case::cancelled("cancelled")]
#[case::expired("expired")]
fn a_terminal_batch_is_never_lost(#[case] status: &str) {
    let fixture = Fixture::new(&[], None, &[], false);
    let now = moment(NOW);
    let day_ago = now
        .checked_sub_signed(TimeDelta::seconds(86_400))
        .expect("the fixture timestamp stays in range");
    assert!(!fixture.lost(status, day_ago, now));
}

#[test]
fn the_stop_watch_loads_once_per_interval() {
    let fixture = Fixture::new(&[], None, &[], false);
    let (stopped, loads) = fixture.watch(
        5.0,
        &[Some("in_progress"), Some("completed")],
        &[0.0_f64, 4.999_f64, 5.0_f64, 10.0_f64],
    );
    assert_eq!(stopped, vec![false, false, true, true]);
    assert_eq!(loads, 2);
}

#[test]
fn a_zero_interval_loads_on_every_call() {
    let fixture = Fixture::new(&[], None, &[], false);
    let (stopped, loads) = fixture.watch(0.0, &[None, Some("failed")], &[7.0_f64, 7.0_f64]);
    assert_eq!(stopped, vec![false, true]);
    assert_eq!(loads, 2);
}

#[test]
fn the_stop_watch_sticks_after_a_stop_status() {
    let fixture = Fixture::new(&[], None, &[], false);
    let (stopped, loads) = fixture.watch(
        0.0,
        &[Some("cancelling"), None],
        &[1.0_f64, 2.0_f64, 3.0_f64],
    );
    assert_eq!(stopped, vec![true, true, true]);
    assert_eq!(loads, 1);
}
