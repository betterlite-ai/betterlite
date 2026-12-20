#![cfg(test)]

use super::{admitted_key_is_active, clear_budget_reservation, key_identity};
use crate::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::identity_rows::{Payload, PydanticBool, key::Expiry};
use chrono::{DateTime, Utc};
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;

#[rstest]
#[case::absent(None, None, true)]
#[case::unblocked(Some(false), None, true)]
#[case::blocked(Some(true), None, false)]
#[case::past(None, Some("2026-01-01T11:59:59Z"), false)]
#[case::equal(None, Some("2026-01-01T12:00:00Z"), true)]
#[case::future(None, Some("2026-01-01T12:00:01Z"), true)]
#[case::offset(None, Some("2026-01-01T13:00:00+01:00"), true)]
#[case::naive(None, Some("2026-01-01T11:59:59"), false)]
#[case::invalid(None, Some("broken"), false)]
#[case::empty(None, Some(""), false)]
#[case::bare_z(None, Some("2099-01-01Z"), true)]
#[case::blocked_future(Some(true), Some("2099-01-01"), false)]
fn active_text(
    #[case] blocked: Option<bool>,
    #[case] expiry: Option<&str>,
    #[case] expected: bool,
) {
    let mut key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    key.view.token.blocked = blocked.map(PydanticBool);
    key.view.token.expires = expiry.map(|text| Expiry::Text(text.to_owned()));
    let now = "2026-01-01T12:00:00Z".parse::<DateTime<Utc>>().unwrap();
    assert_eq!(admitted_key_is_active(&key, now), expected);
}

#[rstest]
#[case::past("2026-01-01T11:59:59Z", false)]
#[case::equal("2026-01-01T12:00:00Z", true)]
#[case::future("2026-01-01T12:00:01Z", true)]
fn active_datetime(#[case] expiry: &str, #[case] expected: bool) {
    let mut key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    key.view.token.expires = Some(Expiry::DateTime(expiry.parse().unwrap()));
    assert_eq!(
        admitted_key_is_active(&key, "2026-01-01T12:00:00Z".parse().unwrap()),
        expected
    );
}

#[test]
fn reader_fields_and_reservation() {
    let mut key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let empty = key_identity(&key);
    assert_eq!(
        (
            empty.token_hash,
            empty.user_id,
            empty.mcp_admitted_user_subject
        ),
        (None, None, false)
    );
    key.view.token.token = Some(SecretString::from("hashed-jwt-stored"));
    key.view.token.user_id = Some("owner".to_owned());
    key.extra.mcp_access.mcp_admitted_user_subject = true;
    key.extra.budget_reservation = Some(Payload(BTreeMap::new()));
    clear_budget_reservation(&mut key);
    assert!(key.extra.budget_reservation.is_none());
    let identity = key_identity(&key);
    assert_eq!(
        (
            identity.token_hash,
            identity.user_id,
            identity.mcp_admitted_user_subject
        ),
        (Some("hashed-jwt-stored"), Some("owner"), true)
    );
    clear_budget_reservation(&mut key);
    assert!(key.extra.budget_reservation.is_none());
}
