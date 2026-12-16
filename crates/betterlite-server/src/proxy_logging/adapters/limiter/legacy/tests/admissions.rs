#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_principal_metadata::principal::logged_api_key;
use betterlite_models::decisions::Json;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::clock::LegacyClock;
use indexmap::IndexMap;

use super::super::admissions::{
    ADMISSION_METADATA_KEY, ADMISSION_TTL_SECONDS, LegacyAdmissions, MAX_ADMISSIONS, event_token,
    request_token, set_request_token, strip_request_token,
};
use super::super::events;
use super::support::{
    ManualLegacyClock, auth, decision, entries, fixture_moment, hashed_key, request,
};

const HALF_TTL_SECONDS: i64 = 43_200;

fn direct_admissions() -> (Arc<ManualLegacyClock>, LegacyAdmissions) {
    let clock = Arc::new(ManualLegacyClock::new(fixture_moment()));
    let port: Arc<dyn LegacyClock> = Arc::clone(&clock);
    let admissions = LegacyAdmissions::new(port);
    (clock, admissions)
}

fn make_success_receipt(admissions: &LegacyAdmissions, call_id: &str) {
    let first = admissions.admit(Some(call_id));
    let second = admissions.admit(Some(call_id));
    admissions.finish_success_hook(Some(first.as_str()));
    assert!(admissions.finish_failure(Some(second.as_str())));
}

fn admit_many(admissions: &LegacyAdmissions, count: usize) -> Vec<String> {
    (0..count).map(|_| admissions.admit(None)).collect()
}

fn event_carrier(token: Json) -> IndexMap<String, Json> {
    entries(&[(
        ADMISSION_METADATA_KEY,
        Json::Object(IndexMap::from([(String::from("token"), token)])),
    )])
}

#[test]
fn legacy_admissions_track_tokens_until_released_or_settled() {
    let (_clock, admissions) = direct_admissions();
    assert_eq!(admissions.active_count(), 0_usize);
    assert!(!admissions.finish_failure(None));
    assert!(!admissions.finish_failure(Some("unknown-token")));
    admissions.finish_success_hook(None);
    admissions.finish_success_hook(Some("unknown-token"));
    assert_eq!(admissions.active_count(), 0_usize);
    let first = admissions.admit(Some("call-1"));
    assert_eq!(first.len(), 36_usize);
    assert_eq!(admissions.active_count(), 1_usize);
    assert_ne!(admissions.active_count(), 0_usize);
    let second = admissions.admit(None);
    assert_ne!(first, second);
    assert_eq!(admissions.active_count(), 2_usize);
    assert!(admissions.finish_failure(Some(first.as_str())));
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(!admissions.finish_failure(Some(first.as_str())));
    assert!(admissions.finish_failure(Some(second.as_str())));
    assert_eq!(admissions.active_count(), 0_usize);
    let settled = admissions.admit(Some("call-2"));
    admissions.finish_success_hook(Some(settled.as_str()));
    assert_eq!(admissions.active_count(), 0_usize);
    assert!(!admissions.finish_failure(Some(settled.as_str())));
}

#[test]
fn legacy_admissions_success_logger_settles_unambiguous_call_ids() {
    let (_clock, admissions) = direct_admissions();
    admissions.finish_success_logger(None);
    admissions.finish_success_logger(Some("missing"));
    assert_eq!(admissions.active_count(), 0_usize);
    let solo = admissions.admit(Some("solo"));
    admissions.finish_success_logger(Some("solo"));
    assert_eq!(admissions.active_count(), 0_usize);
    assert!(!admissions.finish_failure(Some(solo.as_str())));
    let hooked = admissions.admit(Some("hooked"));
    admissions.finish_success_hook(Some(hooked.as_str()));
    let hooked_again = admissions.admit(Some("hooked"));
    admissions.finish_success_logger(Some("hooked"));
    assert_eq!(admissions.active_count(), 0_usize);
    assert!(!admissions.finish_failure(Some(hooked_again.as_str())));
    let first = admissions.admit(Some("shared"));
    let second = admissions.admit(Some("shared"));
    admissions.finish_success_logger(Some("shared"));
    assert_eq!(admissions.active_count(), 2_usize);
    admissions.finish_success_hook(Some(second.as_str()));
    assert_eq!(admissions.active_count(), 1_usize);
    admissions.finish_success_logger(Some("shared"));
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(admissions.finish_failure(Some(first.as_str())));
    assert_eq!(admissions.active_count(), 0_usize);
    let triple = [
        admissions.admit(Some("triple")),
        admissions.admit(Some("triple")),
        admissions.admit(Some("triple")),
    ];
    admissions.finish_success_logger(Some("triple"));
    assert_eq!(admissions.active_count(), 3_usize);
    triple
        .iter()
        .for_each(|token| assert!(admissions.finish_failure(Some(token.as_str()))));
    assert_eq!(admissions.active_count(), 0_usize);
}

#[test]
fn legacy_admissions_refresh_duplicate_receipt_expiry() {
    let (clock, admissions) = direct_admissions();
    let first = admissions.admit(Some("shared"));
    let second = admissions.admit(Some("shared"));
    admissions.finish_success_hook(Some(first.as_str()));
    clock.advance(HALF_TTL_SECONDS);
    let third = admissions.admit(Some("shared"));
    admissions.finish_success_hook(Some(second.as_str()));
    clock.advance(HALF_TTL_SECONDS);
    admissions.finish_success_logger(Some("shared"));
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(admissions.finish_failure(Some(third.as_str())));
    assert_eq!(admissions.active_count(), 0_usize);
}

#[test]
fn legacy_admissions_count_repeated_duplicate_successes() {
    let (_clock, admissions) = direct_admissions();
    let first = admissions.admit(Some("shared"));
    let second = admissions.admit(Some("shared"));
    let third = admissions.admit(Some("shared"));
    admissions.finish_success_hook(Some(first.as_str()));
    admissions.finish_success_hook(Some(second.as_str()));
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(admissions.finish_failure(Some(third.as_str())));
    assert_eq!(admissions.active_count(), 0_usize);
    let active = admissions.admit(Some("shared"));
    admissions.finish_success_logger(Some("shared"));
    assert_eq!(admissions.active_count(), 1_usize);
    admissions.finish_success_logger(Some("shared"));
    assert_eq!(admissions.active_count(), 1_usize);
    admissions.finish_success_logger(Some("shared"));
    assert_eq!(admissions.active_count(), 0_usize);
    assert!(!admissions.finish_failure(Some(active.as_str())));
}

#[test]
fn legacy_admissions_expire_entries_and_receipts_at_the_ttl_boundary() {
    let (clock, admissions) = direct_admissions();
    let old = admissions.admit(Some("old"));
    clock.advance(ADMISSION_TTL_SECONDS.saturating_sub(1_i64));
    assert_eq!(admissions.active_count(), 1_usize);
    clock.advance(1);
    assert_eq!(admissions.active_count(), 0_usize);
    assert!(!admissions.finish_failure(Some(old.as_str())));
    let expiring = admissions.admit(Some("expiring"));
    clock.advance(ADMISSION_TTL_SECONDS);
    assert!(!admissions.finish_failure(Some(expiring.as_str())));
    assert_eq!(admissions.active_count(), 0_usize);
    clock.set(fixture_moment());
    let first = admissions.admit(Some("shared"));
    let second = admissions.admit(Some("shared"));
    admissions.finish_success_hook(Some(first.as_str()));
    clock.advance(ADMISSION_TTL_SECONDS.saturating_sub(1_i64));
    let late = admissions.admit(Some("shared"));
    clock.advance(1);
    assert_eq!(admissions.active_count(), 1_usize);
    admissions.finish_success_logger(Some("shared"));
    assert_eq!(admissions.active_count(), 0_usize);
    assert!(!admissions.finish_failure(Some(late.as_str())));
    assert!(!admissions.finish_failure(Some(second.as_str())));
    let first_inside = admissions.admit(Some("inside"));
    let second_inside = admissions.admit(Some("inside"));
    admissions.finish_success_hook(Some(first_inside.as_str()));
    clock.advance(ADMISSION_TTL_SECONDS.saturating_sub(1_i64));
    admissions.finish_success_logger(Some("inside"));
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(admissions.finish_failure(Some(second_inside.as_str())));
    assert_eq!(admissions.active_count(), 0_usize);
}

#[test]
fn legacy_admissions_cap_entries_and_evict_the_oldest() {
    let (_clock, admissions) = direct_admissions();
    let tokens = admit_many(&admissions, MAX_ADMISSIONS);
    assert_eq!(admissions.active_count(), MAX_ADMISSIONS);
    let first = tokens.first().expect("the first token exists").clone();
    let second = tokens
        .get(1_usize)
        .expect("the second token exists")
        .clone();
    let last = tokens.last().expect("the last token exists").clone();
    let extra = admissions.admit(None);
    assert_eq!(admissions.active_count(), MAX_ADMISSIONS);
    assert!(!admissions.finish_failure(Some(first.as_str())));
    assert!(admissions.finish_failure(Some(second.as_str())));
    assert!(admissions.finish_failure(Some(last.as_str())));
    assert!(admissions.finish_failure(Some(extra.as_str())));
    assert_eq!(
        admissions.active_count(),
        MAX_ADMISSIONS.saturating_sub(3_usize)
    );
}

#[test]
fn legacy_admissions_cap_success_receipts_and_evict_the_oldest() {
    let (_clock, admissions) = direct_admissions();
    (0..MAX_ADMISSIONS)
        .for_each(|index| make_success_receipt(&admissions, &format!("call-{index}")));
    assert_eq!(admissions.active_count(), 0_usize);
    let extra_first = admissions.admit(Some("extra"));
    let extra_second = admissions.admit(Some("extra"));
    admissions.finish_success_hook(Some(extra_first.as_str()));
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(admissions.finish_failure(Some(extra_second.as_str())));
    assert_eq!(admissions.active_count(), 0_usize);
    let active_oldest = admissions.admit(Some("call-0"));
    admissions.finish_success_logger(Some("call-0"));
    assert_eq!(admissions.active_count(), 0_usize);
    assert!(!admissions.finish_failure(Some(active_oldest.as_str())));
    let active_second = admissions.admit(Some("call-1"));
    admissions.finish_success_logger(Some("call-1"));
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(admissions.finish_failure(Some(active_second.as_str())));
    assert_eq!(admissions.active_count(), 0_usize);
}

#[test]
fn legacy_admission_metadata_carrier_round_trips_and_strips() {
    let mut data = request(r#"{"metadata":{"keep":"yes"}}"#);
    assert_eq!(request_token(&data), None);
    let Some(JsonValue::Object(metadata)) = data.get_mut("metadata") else {
        panic!("the request carries metadata");
    };
    set_request_token(metadata, "token-1");
    assert_eq!(request_token(&data).as_deref(), Some("token-1"));
    let Some(JsonValue::Object(metadata)) = data.get("metadata") else {
        panic!("the request carries metadata");
    };
    let Some(JsonValue::Object(carrier)) = metadata.get(ADMISSION_METADATA_KEY) else {
        panic!("the carrier is an object");
    };
    assert_eq!(carrier.get("token"), Some(&JsonValue::from("token-1")));
    assert_eq!(metadata.get("keep"), Some(&JsonValue::from("yes")));
    strip_request_token(&mut data);
    assert_eq!(request_token(&data), None);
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
        String::from(r#"{"metadata":null}"#),
        String::from(r#"{"metadata":{"keep":"yes"}}"#),
        format!(r#"{{"metadata":{{"{ADMISSION_METADATA_KEY}":null}}}}"#),
        format!(r#"{{"metadata":{{"{ADMISSION_METADATA_KEY}":{{}}}}}}"#),
        format!(r#"{{"metadata":{{"{ADMISSION_METADATA_KEY}":{{"token":null}}}}}}"#),
        format!(r#"{{"metadata":{{"{ADMISSION_METADATA_KEY}":{{"token":1}}}}}}"#),
        format!(r#"{{"metadata":{{"{ADMISSION_METADATA_KEY}":{{"token":true}}}}}}"#),
        format!(r#"{{"metadata":{{"{ADMISSION_METADATA_KEY}":{{"token":[]}}}}}}"#),
        format!(r#"{{"metadata":{{"{ADMISSION_METADATA_KEY}":{{"token":{{}}}}}}}}"#),
    ]
    .iter()
    .for_each(|wire| assert_eq!(request_token(&request(wire)), None));
}

#[test]
fn legacy_event_token_rejects_bad_shapes() {
    assert_eq!(
        event_token(&event_carrier(Json::Text(String::from("event-token")))).as_deref(),
        Some("event-token")
    );
    assert_eq!(event_token(&entries(&[])), None);
    assert_eq!(
        event_token(&entries(&[(
            ADMISSION_METADATA_KEY,
            Json::Text(String::from("text")),
        )])),
        None
    );
    assert_eq!(
        event_token(&entries(&[(
            ADMISSION_METADATA_KEY,
            Json::Object(IndexMap::new()),
        )])),
        None
    );
    [
        decision("null"),
        decision("true"),
        decision("1"),
        decision("[]"),
        decision("{}"),
    ]
    .into_iter()
    .for_each(|bad| assert_eq!(event_token(&event_carrier(bad)), None));
}

#[test]
fn legacy_events_parse_request_failure_metadata() {
    let data =
        request(r#"{"metadata":{"user_api_key":"hashed","global_max_parallel_requests":5}}"#);
    assert_eq!(
        events::request_failure_metadata(&data),
        (Some(String::from("hashed")), Some(5_i64))
    );
    let nulls = request(r#"{"metadata":{"user_api_key":null,"global_max_parallel_requests":"5"}}"#);
    assert_eq!(events::request_failure_metadata(&nulls), (None, None));
    assert_eq!(
        events::request_failure_metadata(&request("{}")),
        (None, None)
    );
    let non_object = request(r#"{"metadata":"text"}"#);
    assert_eq!(events::request_failure_metadata(&non_object), (None, None));
    let whole = request(r#"{"metadata":{"global_max_parallel_requests":5.0}}"#);
    assert_eq!(
        events::request_failure_metadata(&whole),
        (None, Some(5_i64))
    );
    let fractional = request(r#"{"metadata":{"global_max_parallel_requests":5.5}}"#);
    assert_eq!(events::request_failure_metadata(&fractional), (None, None));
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
