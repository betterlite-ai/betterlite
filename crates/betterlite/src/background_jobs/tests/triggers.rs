use chrono::{DateTime, TimeDelta, Utc};
use jiff::tz::TimeZoneDatabase;

use crate::background_jobs::triggers::LocalTimeCron;
use crate::scheduled_job_stagger::Trigger as _;

fn instant(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).unwrap()
}

fn pacific_daily(hour: i8, minute: i8) -> LocalTimeCron {
    LocalTimeCron::daily(
        &TimeZoneDatabase::from_env(),
        "America/Los_Angeles",
        hour,
        minute,
    )
    .unwrap()
}

#[test]
fn local_cron_fires_at_nine_in_the_pacific_morning() {
    let trigger = pacific_daily(9, 0);
    let fire = trigger
        .next_fire_time(None, instant(1_780_272_000))
        .unwrap();
    assert_eq!(instant(1_780_329_600), fire);
}

#[test]
fn local_cron_takes_the_daylight_saving_offset_on_the_spring_forward_day() {
    let trigger = pacific_daily(9, 0);
    let fire = trigger
        .next_fire_time(None, instant(1_772_928_000))
        .unwrap();
    assert_eq!(instant(1_772_985_600), fire);
}

#[test]
fn local_cron_takes_the_standard_offset_after_the_fall_back_day() {
    let trigger = pacific_daily(9, 0);
    let fire = trigger
        .next_fire_time(None, instant(1_793_491_200))
        .unwrap();
    assert_eq!(instant(1_793_552_400), fire);
}

#[test]
fn local_cron_moves_to_tomorrow_once_todays_slot_has_passed() {
    let trigger = pacific_daily(9, 0);
    let fire = trigger
        .next_fire_time(None, instant(1_780_344_000))
        .unwrap();
    assert_eq!(instant(1_780_416_000), fire);
}

#[test]
fn local_cron_advances_past_an_already_fired_slot() {
    let trigger = pacific_daily(9, 0);
    let first = trigger
        .next_fire_time(None, instant(1_780_272_000))
        .unwrap();
    let second = trigger.next_fire_time(Some(first), first).unwrap();
    assert_eq!(instant(1_780_416_000), second);
    assert_eq!(TimeDelta::hours(24), second.signed_duration_since(first));
}

#[test]
fn local_cron_fires_at_its_own_slot_when_now_lies_exactly_on_it() {
    let trigger = pacific_daily(9, 0);
    let fire = trigger
        .next_fire_time(None, instant(1_780_329_600))
        .unwrap();
    assert_eq!(instant(1_780_329_600), fire);
}

#[test]
fn local_cron_rejects_an_unusable_hour() {
    let invalid_hour =
        LocalTimeCron::daily(&TimeZoneDatabase::from_env(), "America/Los_Angeles", 24, 0);
    let _error = invalid_hour.err().unwrap();
}

#[test]
fn local_cron_rejects_an_unknown_zone() {
    let unknown_zone = LocalTimeCron::daily(&TimeZoneDatabase::from_env(), "Not/AZone", 9, 0);
    let _error = unknown_zone.err().unwrap();
}
