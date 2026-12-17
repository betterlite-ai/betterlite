#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_principal_metadata::principal::logged_api_key;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::clock::LegacyClock;
use betterlite_rate_limit::windowed_admission::UuidSlotIds;

use super::super::admissions::{
    ADMISSION_REQUEST_KEY, ADMISSION_TTL_SECONDS, FailureLoggerOutcome, FailureLoggerQuery,
    LegacyAdmissions, MAX_RECEIPTS, ReleasedAdmission, TokenRelease,
};
use super::super::events;
use super::support::{
    ManualLegacyClock, auth, decision, entries, fixture_moment, hashed_key, request,
};

const HALF_TTL_SECONDS: i64 = 43_200;

fn direct_admissions() -> (Arc<ManualLegacyClock>, LegacyAdmissions) {
    let clock = Arc::new(ManualLegacyClock::new(fixture_moment()));
    let port: Arc<dyn LegacyClock> = Arc::<ManualLegacyClock>::clone(&clock);
    let admissions = LegacyAdmissions::new(port, Arc::new(UuidSlotIds));
    (clock, admissions)
}

fn request_token(data: &JsonMap) -> Option<&str> {
    data.get(ADMISSION_REQUEST_KEY).and_then(JsonValue::as_str)
}

fn set_request_token(data: &mut JsonMap, token: &str) {
    let _previous = data.insert(ADMISSION_REQUEST_KEY.to_owned(), JsonValue::from(token));
}

fn strip_request_token(data: &mut JsonMap) {
    let _removed = data.remove(ADMISSION_REQUEST_KEY);
}

fn finish_failure_hook(
    admissions: &LegacyAdmissions,
    token: Option<&str>,
) -> Option<ReleasedAdmission> {
    match admissions.release_token(token, None, None) {
        TokenRelease::Released(released) => Some(released),
        TokenRelease::Finished | TokenRelease::Unknown => None,
    }
}

fn make_success_receipt(admissions: &LegacyAdmissions, call_id: &str) {
    let first = admissions.admit(Some(call_id), None, None);
    let second = admissions.admit(Some(call_id), None, None);
    admissions.finish_success_hook(Some(first.as_str()));
    assert!(finish_failure_hook(&admissions, Some(second.as_str())).is_some());
}

fn admit_many(admissions: &LegacyAdmissions, count: usize) -> Vec<String> {
    (0..count)
        .map(|_| admissions.admit(None, None, None))
        .collect()
}

fn logger_query<'query>(
    call_id: Option<&'query str>,
    user_api_key: Option<&'query str>,
) -> FailureLoggerQuery<'query> {
    FailureLoggerQuery {
        call_id,
        user_api_key,
        global_cap: None,
        payload_call_id_present: true,
        skip_release: false,
    }
}

#[test]
fn legacy_admissions_ignore_unknown_tokens() {
    let (_clock, admissions) = direct_admissions();
    assert_eq!(admissions.active_count(), 0_usize);
    assert!(finish_failure_hook(&admissions, None).is_none());
    assert!(finish_failure_hook(&admissions, Some("unknown-token")).is_none());
    admissions.finish_success_hook(None);
    admissions.finish_success_hook(Some("unknown-token"));
    assert_eq!(admissions.active_count(), 0_usize);
}

#[test]
fn legacy_admissions_track_tokens_until_released_or_settled() {
    let (_clock, admissions) = direct_admissions();
    let first = admissions.admit(Some("call-1"), Some("key-1"), None);
    assert_eq!(first.len(), 32_usize);
    assert_eq!(admissions.active_count(), 1_usize);
    let second = admissions.admit(None, Some("key-1"), None);
    assert_ne!(first, second);
    assert_eq!(admissions.active_count(), 2_usize);
    let released = finish_failure_hook(&admissions, Some(first.as_str()))
        .expect("the first admission releases");
    assert_eq!(released.counter_key.as_deref(), Some("key-1"));
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(finish_failure_hook(&admissions, Some(first.as_str())).is_none());
    assert!(finish_failure_hook(&admissions, Some(second.as_str())).is_some());
    assert_eq!(admissions.active_count(), 0_usize);
    let settled = admissions.admit(Some("call-2"), None, None);
    admissions.finish_success_hook(Some(settled.as_str()));
    assert_eq!(admissions.active_count(), 0_usize);
    assert!(finish_failure_hook(&admissions, Some(settled.as_str())).is_none());
}

#[test]
fn legacy_admissions_success_logger_settles_unambiguous_call_ids() {
    let (_clock, admissions) = direct_admissions();
    admissions.finish_success_logger(None);
    admissions.finish_success_logger(Some("missing"));
    assert_eq!(admissions.active_count(), 0_usize);
    let solo = admissions.admit(Some("solo"), None, None);
    admissions.finish_success_logger(Some("solo"));
    assert_eq!(admissions.active_count(), 0_usize);
    assert!(finish_failure_hook(&admissions, Some(solo.as_str())).is_none());
    let hooked = admissions.admit(Some("hooked"), None, None);
    admissions.finish_success_hook(Some(hooked.as_str()));
    let hooked_again = admissions.admit(Some("hooked"), None, None);
    admissions.finish_success_logger(Some("hooked"));
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(finish_failure_hook(&admissions, Some(hooked_again.as_str())).is_some());
    assert_eq!(admissions.active_count(), 0_usize);
}

#[test]
fn legacy_admissions_success_logger_leaves_ambiguous_entries() {
    let (_clock, admissions) = direct_admissions();
    let first = admissions.admit(Some("shared"), None, None);
    let second = admissions.admit(Some("shared"), None, None);
    admissions.finish_success_logger(Some("shared"));
    assert_eq!(admissions.active_count(), 2_usize);
    admissions.finish_success_hook(Some(second.as_str()));
    assert_eq!(admissions.active_count(), 1_usize);
    admissions.finish_success_logger(Some("shared"));
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(finish_failure_hook(&admissions, Some(first.as_str())).is_some());
    assert_eq!(admissions.active_count(), 0_usize);
    let triple = [
        admissions.admit(Some("triple"), None, None),
        admissions.admit(Some("triple"), None, None),
        admissions.admit(Some("triple"), None, None),
    ];
    admissions.finish_success_logger(Some("triple"));
    assert_eq!(admissions.active_count(), 3_usize);
    triple.iter().for_each(|token| {
        assert!(finish_failure_hook(&admissions, Some(token.as_str())).is_some())
    });
    assert_eq!(admissions.active_count(), 0_usize);
}

#[test]
fn legacy_admissions_success_logger_after_call_id_reuse_keeps_new_admission() {
    let (_clock, admissions) = direct_admissions();
    let first = admissions.admit(Some("reused"), Some("key-1"), None);
    admissions.finish_success_hook(Some(first.as_str()));
    let second = admissions.admit(Some("reused"), Some("key-1"), None);
    admissions.finish_success_logger(Some("reused"));
    assert_eq!(admissions.active_count(), 1_usize);
    let released = finish_failure_hook(&admissions, Some(second.as_str()))
        .expect("the newer admission stays releasable");
    assert_eq!(released.counter_key.as_deref(), Some("key-1"));
    assert_eq!(admissions.active_count(), 0_usize);
}

#[test]
fn legacy_admissions_failure_receipt_keeps_reused_call_id_logger_from_releasing() {
    let (_clock, admissions) = direct_admissions();
    let first = admissions.admit(Some("reused"), Some("key-1"), None);
    assert!(finish_failure_hook(&admissions, Some(first.as_str())).is_some());
    let second = admissions.admit(Some("reused"), Some("key-1"), None);
    assert_eq!(
        admissions.finish_failure_logger(logger_query(Some("reused"), Some("key-1"))),
        FailureLoggerOutcome::AlreadyReleased
    );
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(finish_failure_hook(&admissions, Some(second.as_str())).is_some());
    assert_eq!(admissions.active_count(), 0_usize);
}

#[test]
fn legacy_admissions_refresh_duplicate_receipt_expiry() {
    let (clock, admissions) = direct_admissions();
    let first = admissions.admit(Some("shared"), None, None);
    let second = admissions.admit(Some("shared"), None, None);
    admissions.finish_success_hook(Some(first.as_str()));
    clock.advance(HALF_TTL_SECONDS);
    let third = admissions.admit(Some("shared"), None, None);
    admissions.finish_success_hook(Some(second.as_str()));
    clock.advance(HALF_TTL_SECONDS);
    admissions.finish_success_logger(Some("shared"));
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(finish_failure_hook(&admissions, Some(third.as_str())).is_some());
    assert_eq!(admissions.active_count(), 0_usize);
}

#[test]
fn legacy_admissions_count_repeated_duplicate_successes() {
    let (_clock, admissions) = direct_admissions();
    let first = admissions.admit(Some("shared"), None, None);
    let second = admissions.admit(Some("shared"), None, None);
    let third = admissions.admit(Some("shared"), None, None);
    admissions.finish_success_hook(Some(first.as_str()));
    admissions.finish_success_hook(Some(second.as_str()));
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(finish_failure_hook(&admissions, Some(third.as_str())).is_some());
    assert_eq!(admissions.active_count(), 0_usize);
    let active = admissions.admit(Some("shared"), None, None);
    admissions.finish_success_logger(Some("shared"));
    assert_eq!(admissions.active_count(), 1_usize);
    admissions.finish_success_logger(Some("shared"));
    assert_eq!(admissions.active_count(), 1_usize);
    admissions.finish_success_logger(Some("shared"));
    assert_eq!(admissions.active_count(), 0_usize);
    assert!(finish_failure_hook(&admissions, Some(active.as_str())).is_none());
}

#[test]
fn legacy_admissions_expire_entries_at_the_ttl_boundary() {
    let (clock, admissions) = direct_admissions();
    let old = admissions.admit(Some("old"), None, None);
    clock.advance(ADMISSION_TTL_SECONDS.saturating_sub(1_i64));
    assert_eq!(admissions.active_count(), 1_usize);
    clock.advance(1);
    assert_eq!(admissions.active_count(), 0_usize);
    assert!(finish_failure_hook(&admissions, Some(old.as_str())).is_none());
    let expiring = admissions.admit(Some("expiring"), None, None);
    clock.advance(ADMISSION_TTL_SECONDS);
    assert!(finish_failure_hook(&admissions, Some(expiring.as_str())).is_none());
    assert_eq!(admissions.active_count(), 0_usize);
}

#[test]
fn legacy_admissions_expire_receipts_at_the_ttl_boundary() {
    let (clock, admissions) = direct_admissions();
    let first = admissions.admit(Some("shared"), None, None);
    let second = admissions.admit(Some("shared"), None, None);
    admissions.finish_success_hook(Some(first.as_str()));
    clock.advance(ADMISSION_TTL_SECONDS.saturating_sub(1_i64));
    let late = admissions.admit(Some("shared"), None, None);
    clock.advance(1);
    assert_eq!(admissions.active_count(), 1_usize);
    admissions.finish_success_logger(Some("shared"));
    assert_eq!(admissions.active_count(), 0_usize);
    assert!(finish_failure_hook(&admissions, Some(late.as_str())).is_none());
    assert!(finish_failure_hook(&admissions, Some(second.as_str())).is_none());
    let first_inside = admissions.admit(Some("inside"), None, None);
    let second_inside = admissions.admit(Some("inside"), None, None);
    admissions.finish_success_hook(Some(first_inside.as_str()));
    clock.advance(ADMISSION_TTL_SECONDS.saturating_sub(1_i64));
    admissions.finish_success_logger(Some("inside"));
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(finish_failure_hook(&admissions, Some(second_inside.as_str())).is_some());
    assert_eq!(admissions.active_count(), 0_usize);
}

#[test]
fn legacy_admissions_keep_live_admissions_past_the_receipt_limit() {
    let (_clock, admissions) = direct_admissions();
    let count = MAX_RECEIPTS.saturating_add(1_usize);
    let tokens = admit_many(&admissions, count);
    assert_eq!(admissions.active_count(), count);
    let oldest = tokens.first().expect("the oldest token exists").clone();
    let newest = tokens.last().expect("the newest token exists").clone();
    assert!(finish_failure_hook(&admissions, Some(oldest.as_str())).is_some());
    assert_eq!(admissions.active_count(), MAX_RECEIPTS);
    assert!(finish_failure_hook(&admissions, Some(oldest.as_str())).is_none());
    assert!(finish_failure_hook(&admissions, Some(newest.as_str())).is_some());
    assert_eq!(
        admissions.active_count(),
        MAX_RECEIPTS.saturating_sub(1_usize)
    );
}

#[test]
fn legacy_admissions_cap_success_receipts_and_evict_the_oldest() {
    let (_clock, admissions) = direct_admissions();
    (0..MAX_RECEIPTS).for_each(|index| make_success_receipt(&admissions, &format!("call-{index}")));
    assert_eq!(admissions.active_count(), 0_usize);
    let extra_first = admissions.admit(Some("extra"), None, None);
    let extra_second = admissions.admit(Some("extra"), None, None);
    admissions.finish_success_hook(Some(extra_first.as_str()));
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(finish_failure_hook(&admissions, Some(extra_second.as_str())).is_some());
    assert_eq!(admissions.active_count(), 0_usize);
    let active_oldest = admissions.admit(Some("call-0"), None, None);
    admissions.finish_success_logger(Some("call-0"));
    assert_eq!(admissions.active_count(), 0_usize);
    assert!(finish_failure_hook(&admissions, Some(active_oldest.as_str())).is_none());
    let active_second = admissions.admit(Some("call-1"), None, None);
    admissions.finish_success_logger(Some("call-1"));
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(finish_failure_hook(&admissions, Some(active_second.as_str())).is_some());
    assert_eq!(admissions.active_count(), 0_usize);
}

#[test]
fn legacy_admissions_expire_failure_receipts_at_the_ttl_boundary() {
    let (inside_clock, inside) = direct_admissions();
    let inside_first = inside.admit(Some("released"), Some("key-1"), None);
    assert!(finish_failure_hook(&inside, Some(inside_first.as_str())).is_some());
    inside_clock.advance(ADMISSION_TTL_SECONDS.saturating_sub(1_i64));
    let inside_active = inside.admit(Some("released"), Some("key-1"), None);
    assert_eq!(
        inside.finish_failure_logger(logger_query(Some("released"), Some("key-1"))),
        FailureLoggerOutcome::AlreadyReleased
    );
    assert!(finish_failure_hook(&inside, Some(inside_active.as_str())).is_some());
    let (boundary_clock, boundary) = direct_admissions();
    let boundary_first = boundary.admit(Some("released"), Some("key-1"), None);
    assert!(finish_failure_hook(&boundary, Some(boundary_first.as_str())).is_some());
    boundary_clock.advance(ADMISSION_TTL_SECONDS);
    let boundary_active = boundary.admit(Some("released"), Some("key-1"), None);
    assert_eq!(
        boundary.finish_failure_logger(logger_query(Some("released"), Some("key-1"))),
        FailureLoggerOutcome::Released
    );
    assert_eq!(boundary.active_count(), 0_usize);
    assert!(finish_failure_hook(&boundary, Some(boundary_active.as_str())).is_none());
}

#[test]
fn legacy_admissions_cap_finished_tokens_and_evict_the_oldest() {
    let (_clock, admissions) = direct_admissions();
    let tokens = admit_many(&admissions, MAX_RECEIPTS);
    tokens
        .iter()
        .for_each(|entry| admissions.finish_success_hook(Some(entry.as_str())));
    let oldest = tokens.first().expect("the oldest token exists");
    assert_eq!(
        admissions.release_token(Some(oldest.as_str()), None, None),
        TokenRelease::Finished
    );
    let second = tokens.get(1).expect("the second token exists");
    let extra = admissions.admit(None, None, None);
    admissions.finish_success_hook(Some(extra.as_str()));
    assert_eq!(
        admissions.release_token(Some(oldest.as_str()), None, None),
        TokenRelease::Unknown
    );
    assert_eq!(
        admissions.release_token(Some(second.as_str()), None, None),
        TokenRelease::Finished
    );
}

#[test]
fn legacy_admission_request_carrier_round_trips_and_strips() {
    let mut data = request(r#"{"metadata":{"keep":"yes"}}"#);
    assert_eq!(request_token(&data), None);
    set_request_token(&mut data, "token-1");
    assert_eq!(request_token(&data), Some("token-1"));
    assert_eq!(
        data.get(ADMISSION_REQUEST_KEY),
        Some(&JsonValue::from("token-1"))
    );
    let Some(JsonValue::Object(metadata)) = data.get("metadata") else {
        panic!("the request carries metadata");
    };
    assert_eq!(metadata.len(), 1_usize);
    assert_eq!(metadata.get("keep"), Some(&JsonValue::from("yes")));
    strip_request_token(&mut data);
    assert_eq!(request_token(&data), None);
    assert!(data.get(ADMISSION_REQUEST_KEY).is_none());
    let Some(JsonValue::Object(metadata)) = data.get("metadata") else {
        panic!("the request keeps its metadata");
    };
    assert_eq!(metadata.len(), 1_usize);
    assert_eq!(metadata.get("keep"), Some(&JsonValue::from("yes")));
    let mut other = request(r#"{"metadata":"text"}"#);
    strip_request_token(&mut other);
    assert_eq!(request_token(&other), None);
    let mut no_metadata = request(r#"{"model":"gpt-test"}"#);
    strip_request_token(&mut no_metadata);
    assert_eq!(request_token(&no_metadata), None);
}

#[test]
fn legacy_request_token_rejects_bad_shapes() {
    [
        String::from("{}"),
        String::from(r#"{"metadata":null}"#),
        String::from(r#"{"metadata":{"keep":"yes"}}"#),
        format!(r#"{{"metadata":{{"{ADMISSION_REQUEST_KEY}":"token-1"}}}}"#),
        format!(r#"{{"{ADMISSION_REQUEST_KEY}":null}}"#),
        format!(r#"{{"{ADMISSION_REQUEST_KEY}":1}}"#),
        format!(r#"{{"{ADMISSION_REQUEST_KEY}":true}}"#),
        format!(r#"{{"{ADMISSION_REQUEST_KEY}":[]}}"#),
        format!(r#"{{"{ADMISSION_REQUEST_KEY}":{{}}}}"#),
    ]
    .iter()
    .for_each(|wire| assert_eq!(request_token(&request(wire)), None));
    let valid = request(&format!(r#"{{"{ADMISSION_REQUEST_KEY}":"token-1"}}"#));
    assert_eq!(request_token(&valid), Some("token-1"));
}

#[test]
fn legacy_failure_lookup_releases_tokenless_admission_with_captured_identity() {
    let (_clock, admissions) = direct_admissions();
    let token = admissions.admit(Some("guarded"), Some("real-key"), Some(4_i64));
    let released = admissions
        .finish_failure_lookup(Some("guarded"), Some("real-key"), Some(4_i64))
        .expect("the tokenless lookup releases the admission");
    assert_eq!(released.counter_key.as_deref(), Some("real-key"));
    assert_eq!(released.global_cap, Some(4_i64));
    assert_eq!(admissions.active_count(), 0_usize);
    assert!(finish_failure_hook(&admissions, Some(token.as_str())).is_none());
    let _skipped = admissions.admit(Some("kept"), Some("real-key"), None);
    assert_eq!(
        admissions.finish_failure_logger(FailureLoggerQuery {
            call_id: Some("kept"),
            user_api_key: Some("real-key"),
            global_cap: None,
            payload_call_id_present: true,
            skip_release: true,
        }),
        FailureLoggerOutcome::Missing
    );
    assert_eq!(admissions.active_count(), 1_usize);
    assert_eq!(
        admissions.finish_failure_logger(logger_query(Some("kept"), Some("real-key"))),
        FailureLoggerOutcome::Released
    );
    assert_eq!(admissions.active_count(), 0_usize);
}

#[test]
fn legacy_failure_lookup_rejects_another_keys_matching_call_id() {
    let (_clock, admissions) = direct_admissions();
    let other = admissions.admit(Some("shared"), Some("other-key"), None);
    let mine = admissions.admit(Some("shared"), Some("real-key"), None);
    assert!(
        admissions
            .finish_failure_lookup(Some("shared"), Some("intruder-key"), None)
            .is_none()
    );
    assert_eq!(admissions.active_count(), 2_usize);
    let released = admissions
        .finish_failure_lookup(Some("shared"), Some("real-key"), None)
        .expect("the matching key releases its own admission");
    assert_eq!(released.counter_key.as_deref(), Some("real-key"));
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(finish_failure_hook(&admissions, Some(mine.as_str())).is_none());
    assert!(finish_failure_hook(&admissions, Some(other.as_str())).is_some());
    assert_eq!(admissions.active_count(), 0_usize);
    let active = admissions.admit(Some("active"), Some("real-key"), None);
    assert!(
        admissions
            .finish_failure_lookup(Some("unknown"), Some("real-key"), None)
            .is_none()
    );
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(finish_failure_hook(&admissions, Some(active.as_str())).is_some());
}

#[test]
fn legacy_release_token_checks_context_and_rejects_finished_tokens() {
    let (_clock, admissions) = direct_admissions();
    let token = admissions.admit(Some("shared"), Some("key-1"), None);
    assert_eq!(
        admissions.release_token(Some(token.as_str()), Some("other"), Some("key-1")),
        TokenRelease::Unknown
    );
    assert_eq!(
        admissions.release_token(Some(token.as_str()), Some("shared"), Some("key-2")),
        TokenRelease::Unknown
    );
    assert_eq!(admissions.active_count(), 1_usize);
    let released = admissions.release_token(Some(token.as_str()), Some("shared"), Some("key-1"));
    assert!(matches!(released, TokenRelease::Released(_)));
    assert_eq!(admissions.active_count(), 0_usize);
    let reused = admissions.admit(Some("shared"), Some("key-1"), None);
    assert_eq!(
        admissions.release_token(Some(token.as_str()), Some("shared"), Some("key-1")),
        TokenRelease::Finished
    );
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(matches!(
        admissions.release_token(Some(reused.as_str()), Some("shared"), Some("key-1")),
        TokenRelease::Released(_)
    ));
}

#[test]
fn legacy_failure_logger_release_records_receipt_for_reused_call_id() {
    let (_clock, admissions) = direct_admissions();
    assert_eq!(
        admissions.finish_failure_logger(logger_query(Some("shared"), Some("key-1"))),
        FailureLoggerOutcome::Missing
    );
    let first = admissions.admit(Some("shared"), Some("key-1"), None);
    assert_eq!(
        admissions.finish_failure_logger(logger_query(Some("shared"), Some("key-1"))),
        FailureLoggerOutcome::Released
    );
    let second = admissions.admit(Some("shared"), Some("key-1"), None);
    let duplicate = admissions.finish_failure_logger(logger_query(Some("shared"), Some("key-1")));
    assert_eq!(duplicate, FailureLoggerOutcome::AlreadyReleased);
    assert!(finish_failure_hook(&admissions, Some(first.as_str())).is_none());
    assert!(finish_failure_hook(&admissions, Some(second.as_str())).is_some());
}

#[test]
fn legacy_failure_logger_prefers_matching_global_cap_on_shared_call_ids() {
    let (_clock, admissions) = direct_admissions();
    let plain = admissions.admit(Some("shared"), Some("key-1"), None);
    let limited = admissions.admit(Some("shared"), Some("key-1"), Some(3_i64));
    assert_eq!(
        admissions.finish_failure_logger(FailureLoggerQuery {
            call_id: Some("shared"),
            user_api_key: Some("key-1"),
            global_cap: Some(3_i64),
            payload_call_id_present: true,
            skip_release: false,
        }),
        FailureLoggerOutcome::Released
    );
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(finish_failure_hook(&admissions, Some(limited.as_str())).is_none());
    assert!(finish_failure_hook(&admissions, Some(plain.as_str())).is_some());
}

#[test]
fn legacy_events_parse_failure_metadata() {
    let identified = entries(&[
        ("user_api_key", decision(r#""hashed""#)),
        ("global_max_parallel_requests", decision("5")),
    ]);
    assert_eq!(
        events::failure_metadata(&identified),
        (Some("hashed"), Some(5_i64))
    );
    let nulls = entries(&[
        ("user_api_key", decision("null")),
        ("global_max_parallel_requests", decision(r#""5""#)),
    ]);
    assert_eq!(events::failure_metadata(&nulls), (None, None));
    assert_eq!(events::failure_metadata(&entries(&[])), (None, None));
    let whole = entries(&[("global_max_parallel_requests", decision("5.0"))]);
    assert_eq!(events::failure_metadata(&whole), (None, Some(5_i64)));
    let fractional = entries(&[("global_max_parallel_requests", decision("5.5"))]);
    assert_eq!(events::failure_metadata(&fractional), (None, None));
}

#[test]
fn legacy_events_derive_authenticated_user_key() {
    let regular = auth(r#"{"api_key":"key-1"}"#);
    let regular_facts = events::principal_facts(&regular);
    assert_eq!(
        logged_api_key(&regular_facts).map(str::to_owned),
        Some(hashed_key(&regular))
    );
    let session = auth(
        r#"{"api_key":"key-1","key_alias":"alias-1","is_session_token":true,"max_budget":12.5,"team_id":"team-1","team_alias":"team-alias","project_id":"project-1","org_id":"org-1","user_id":"user-1","budget_reset_at":"2024-01-01T00:00:00"}"#,
    );
    let session_facts = events::principal_facts(&session);
    assert_eq!(
        logged_api_key(&session_facts).map(str::to_owned),
        Some(String::from("alias-1"))
    );
    let missing = auth("{}");
    let missing_facts = events::principal_facts(&missing);
    assert_eq!(logged_api_key(&missing_facts), None);
}
