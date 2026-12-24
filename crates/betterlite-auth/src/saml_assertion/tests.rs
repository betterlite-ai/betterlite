#![cfg(test)]

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::saml_assertion::SamlAttributeOverrides;
use rstest::rstest;

use super::attributes::{EMAIL_CANDIDATES, attribute_values, identity_from_assertion};
use super::binding::{
    BindingInput, SamlReplayCache, enforce_response_binding, replay_guard_ttl,
    response_in_response_to,
};
use super::decode::{MAX_POST_BYTES, decode_saml_post, decode_saml_response};
use super::error::SamlAssertionError;
use crate::auth_cache::{AuthCache, gateway_cache};
use crate::saml_provider::cache::SamlCache as _;
use crate::saml_provider::verify::{VerifiedAssertion, VerifiedAttribute, VerifiedResponse};
use crate::saml_signature::document;
use crate::user_roles::UserRole;

const NOW: i64 = 1_800_000_000;
const REQUEST_ID: &str = "ONELOGIN_request";

struct FakeReplay {
    markers: Vec<String>,
    count: Option<f64>,
    shared: bool,
    consumed: Mutex<Vec<(String, u32)>>,
}

#[async_trait]
impl SamlReplayCache for FakeReplay {
    async fn has_authn_request(&self, cache_key: &str) -> bool {
        self.markers.iter().any(|marker| marker == cache_key)
    }

    async fn consume_assertion(&self, cache_key: &str, ttl_seconds: u32) -> Option<f64> {
        self.consumed
            .lock()
            .unwrap()
            .push((cache_key.to_owned(), ttl_seconds));
        self.count
    }

    fn shared(&self) -> bool {
        self.shared
    }
}

fn replay(markers: &[&str], count: Option<f64>, shared: bool) -> FakeReplay {
    FakeReplay {
        markers: markers
            .iter()
            .map(|marker| format!("saml_authn_request:{marker}"))
            .collect(),
        count,
        shared,
        consumed: Mutex::new(Vec::new()),
    }
}

fn solicited_cache(count: Option<f64>) -> FakeReplay {
    replay(&[REQUEST_ID], count, false)
}

fn attribute(name: &str, values: &[&str]) -> VerifiedAttribute {
    VerifiedAttribute {
        name: name.to_owned(),
        values: values.iter().map(|value| (*value).to_owned()).collect(),
    }
}

fn assertion(subject: Option<&str>, attributes: Vec<VerifiedAttribute>) -> VerifiedAssertion {
    VerifiedAssertion {
        assertion_id: Some("_assertion_one".to_owned()),
        subject: subject.map(str::to_owned),
        name_id_format: None,
        session_index: None,
        issuer: Some("urn:idp".to_owned()),
        audience: vec!["urn:sp".to_owned()],
        in_response_to: None,
        not_on_or_after: None,
        attributes,
        signed_assertion: true,
        signed_response: false,
    }
}

fn response(in_response_to: Option<&str>, assertions: Vec<VerifiedAssertion>) -> VerifiedResponse {
    VerifiedResponse {
        in_response_to: in_response_to.map(str::to_owned),
        issuer: Some("urn:idp".to_owned()),
        destination: Some("https://proxy.example/sso/saml/callback".to_owned()),
        assertions,
        signed_response: false,
    }
}

fn solicited() -> VerifiedResponse {
    response(Some(REQUEST_ID), vec![assertion(Some("alice"), Vec::new())])
}

const fn input(browser_request_id: Option<&str>, allow_unsolicited: bool) -> BindingInput<'_> {
    BindingInput {
        browser_request_id,
        allow_unsolicited,
        now: NOW,
    }
}

fn memory_cache() -> AuthCache<DualCache<LocalMemoryOps>> {
    let tier = || Arc::new(LocalMemoryOps::new(1024, Arc::new(|| 0.0_f64)).unwrap());
    let settings = DualCacheSettings {
        default_in_memory_ttl: None,
        default_redis_ttl: None,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    };
    gateway_cache(tier(), tier(), None, settings, 60.0_f64)
}

#[tokio::test]
async fn solicited_response_binds_to_the_browser_cookie_and_counts_the_assertion() {
    let cache = solicited_cache(Some(1.0_f64));
    let verified = solicited();

    let bound = enforce_response_binding(&verified, &cache, &input(Some(REQUEST_ID), false))
        .await
        .unwrap();

    assert_eq!(bound.assertion_id.as_deref(), Some("_assertion_one"));
    assert_eq!(
        *cache.consumed.lock().unwrap(),
        vec![("saml_consumed_assertion:_assertion_one".to_owned(), 3600)]
    );
}

#[rstest]
#[case::cookie_mismatch(Some("ONELOGIN_other"))]
#[case::cookie_absent(None)]
#[case::cookie_prefix(Some("ONELOGIN_"))]
#[tokio::test]
async fn solicited_response_needs_the_matching_browser_cookie(#[case] browser: Option<&str>) {
    let cache = solicited_cache(Some(1.0_f64));

    let error = enforce_response_binding(&solicited(), &cache, &input(browser, true))
        .await
        .unwrap_err();

    assert_eq!(error, SamlAssertionError::NotBound);
    assert!(cache.consumed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn solicited_response_needs_a_stored_authn_request() {
    let cache = replay(&["ONELOGIN_other"], Some(1.0_f64), false);

    let error = enforce_response_binding(&solicited(), &cache, &input(Some(REQUEST_ID), true))
        .await
        .unwrap_err();

    assert_eq!(error, SamlAssertionError::UnknownRequest);
}

#[rstest]
#[case::response_id(Some(REQUEST_ID), None, Some(REQUEST_ID))]
#[case::response_id_wins(Some(REQUEST_ID), Some("ONELOGIN_subject"), Some(REQUEST_ID))]
#[case::subject_confirmation(None, Some("ONELOGIN_subject"), Some("ONELOGIN_subject"))]
#[case::empty_response_id(Some(""), Some("ONELOGIN_subject"), Some("ONELOGIN_subject"))]
#[case::unsolicited(None, None, None)]
#[case::empty_and_absent(Some(""), None, None)]
fn in_response_to_reads_the_response_then_the_subject_confirmation(
    #[case] on_response: Option<&str>,
    #[case] on_confirmation: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let mut confirmed = assertion(Some("alice"), Vec::new());
    confirmed.in_response_to = on_confirmation.map(str::to_owned);
    let verified = response(on_response, vec![confirmed]);

    assert_eq!(response_in_response_to(&verified), expected);
}

#[tokio::test]
async fn subject_confirmation_request_id_makes_the_response_solicited() {
    let mut confirmed = assertion(Some("alice"), Vec::new());
    confirmed.in_response_to = Some(REQUEST_ID.to_owned());
    let verified = response(None, vec![confirmed]);
    let cache = solicited_cache(None);

    let unbound = enforce_response_binding(&verified, &cache, &input(None, true))
        .await
        .unwrap_err();
    let bound = enforce_response_binding(&verified, &cache, &input(Some(REQUEST_ID), false)).await;

    assert_eq!(unbound, SamlAssertionError::NotBound);
    assert_eq!(bound.unwrap().subject.as_deref(), Some("alice"));
}

#[rstest]
#[case::browser_cookie_present(Some(REQUEST_ID), true, replay(&[], Some(1.0_f64), true), SamlAssertionError::NotBound)]
#[case::empty_browser_cookie(Some(""), true, replay(&[], Some(1.0_f64), true), SamlAssertionError::NotBound)]
#[case::disabled(None, false, replay(&[], Some(1.0_f64), true), SamlAssertionError::UnsolicitedDisabled)]
#[case::disabled_before_redis(None, false, replay(&[], Some(1.0_f64), false), SamlAssertionError::UnsolicitedDisabled)]
#[case::no_shared_redis(None, true, replay(&[], Some(1.0_f64), false), SamlAssertionError::UnsolicitedWithoutRedis)]
#[tokio::test]
async fn unsolicited_response_policy(
    #[case] browser: Option<&str>,
    #[case] allow: bool,
    #[case] cache: FakeReplay,
    #[case] expected: SamlAssertionError,
) {
    let verified = response(None, vec![assertion(Some("alice"), Vec::new())]);

    let error = enforce_response_binding(&verified, &cache, &input(browser, allow))
        .await
        .unwrap_err();

    assert_eq!(error, expected);
    assert!(cache.consumed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unsolicited_response_passes_with_the_flag_and_shared_redis() {
    let cache = replay(&[], Some(1.0_f64), true);
    let verified = response(None, vec![assertion(Some("alice"), Vec::new())]);

    let bound = enforce_response_binding(&verified, &cache, &input(None, true)).await;

    assert_eq!(bound.unwrap().subject.as_deref(), Some("alice"));
    assert_eq!(cache.consumed.lock().unwrap().len(), 1);
}

#[rstest]
#[case::second_use(Some(2.0_f64), true)]
#[case::many_uses(Some(7.0_f64), true)]
#[case::first_use(Some(1.0_f64), false)]
#[case::no_count_is_accepted(None, false)]
#[tokio::test]
async fn replay_guard_refuses_a_counter_above_one(
    #[case] count: Option<f64>,
    #[case] refused: bool,
) {
    let cache = solicited_cache(count);
    let verified = solicited();

    let outcome =
        enforce_response_binding(&verified, &cache, &input(Some(REQUEST_ID), false)).await;

    assert_eq!(
        outcome.err(),
        refused.then_some(SamlAssertionError::Replayed)
    );
}

#[rstest]
#[case::no_assertion(Vec::new())]
#[case::no_assertion_id(vec![VerifiedAssertion { assertion_id: None, ..assertion(Some("alice"), Vec::new()) }])]
#[tokio::test]
async fn binding_needs_an_assertion_id(#[case] assertions: Vec<VerifiedAssertion>) {
    let cache = solicited_cache(Some(1.0_f64));
    let verified = response(Some(REQUEST_ID), assertions);

    let error = enforce_response_binding(&verified, &cache, &input(Some(REQUEST_ID), false))
        .await
        .unwrap_err();

    assert_eq!(error, SamlAssertionError::MissingAssertionId);
    assert!(cache.consumed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn binding_counts_an_empty_assertion_id() {
    let cache = solicited_cache(Some(1.0_f64));
    let verified = response(
        Some(REQUEST_ID),
        vec![VerifiedAssertion {
            assertion_id: Some(String::new()),
            not_on_or_after: Some(NOW + 7200),
            ..assertion(Some("alice"), Vec::new())
        }],
    );

    enforce_response_binding(&verified, &cache, &input(Some(REQUEST_ID), false))
        .await
        .unwrap();

    assert_eq!(
        *cache.consumed.lock().unwrap(),
        vec![("saml_consumed_assertion:".to_owned(), 7200)]
    );
}

#[rstest]
#[case::absent(None, 3600)]
#[case::already_past(Some(NOW - 10), 3600)]
#[case::short_window(Some(NOW + 100), 3600)]
#[case::at_the_floor(Some(NOW + 3600), 3600)]
#[case::just_above_the_floor(Some(NOW + 3601), 3601)]
#[case::inside(Some(NOW + 7200), 7200)]
#[case::just_below_the_cap(Some(NOW + 86_399), 86_399)]
#[case::at_the_cap(Some(NOW + 86_400), 86_400)]
#[case::past_the_cap(Some(NOW + 86_401), 86_400)]
#[case::far_future(Some(i64::MAX), 86_400)]
#[case::far_past(Some(i64::MIN), 3600)]
fn replay_guard_ttl_is_clamped_between_an_hour_and_a_day(
    #[case] not_on_or_after: Option<i64>,
    #[case] expected: u32,
) {
    assert_eq!(replay_guard_ttl(not_on_or_after, NOW), expected);
}

#[tokio::test]
async fn the_auth_cache_reads_the_login_marker_and_counts_each_assertion_use() {
    let cache = memory_cache();
    cache
        .put_authn_request(&format!("saml_authn_request:{REQUEST_ID}"), 600.0_f64)
        .await
        .unwrap();
    let verified = solicited();

    let first = enforce_response_binding(&verified, &cache, &input(Some(REQUEST_ID), false)).await;
    let replayed =
        enforce_response_binding(&verified, &cache, &input(Some(REQUEST_ID), false)).await;
    let mut other = solicited();
    other.assertions[0].assertion_id = Some("_assertion_two".to_owned());
    let reused_request =
        enforce_response_binding(&other, &cache, &input(Some(REQUEST_ID), false)).await;

    assert_eq!(
        first.unwrap().assertion_id.as_deref(),
        Some("_assertion_one")
    );
    assert_eq!(replayed.unwrap_err(), SamlAssertionError::Replayed);
    assert_eq!(
        reused_request.unwrap().assertion_id.as_deref(),
        Some("_assertion_two")
    );
    assert!(
        cache
            .has_authn_request(&format!("saml_authn_request:{REQUEST_ID}"))
            .await
    );
    assert!(
        !cache
            .has_authn_request("saml_authn_request:ONELOGIN_other")
            .await
    );
    assert!(!cache.shared());
}

#[tokio::test]
async fn the_auth_cache_counter_starts_at_one() {
    let cache = Arc::new(memory_cache());

    let first = cache
        .consume_assertion("saml_consumed_assertion:_a", 3600)
        .await;
    let second = cache
        .consume_assertion("saml_consumed_assertion:_a", 3600)
        .await;

    assert_eq!(first.map(f64::to_bits), Some(1.0_f64.to_bits()));
    assert_eq!(second.map(f64::to_bits), Some(2.0_f64.to_bits()));
    assert!(!SamlReplayCache::shared(&cache));
    assert!(!cache.has_authn_request("saml_consumed_assertion:_b").await);
}

#[rstest]
#[case::override_first(Some("corp"), &[("corp", &["o@example.com"][..]), ("email", &["e@example.com"][..])], &["o@example.com"][..])]
#[case::override_missing_falls_back(Some("corp"), &[("email", &["e@example.com"][..])], &["e@example.com"][..])]
#[case::candidate_order(None, &[("mail", &["m@example.com"][..]), ("urn:oid:0.9.2342.19200300.100.1.3", &["u@example.com"][..])], &["u@example.com"][..])]
#[case::empty_list_is_skipped(None, &[("urn:oid:0.9.2342.19200300.100.1.3", &[][..]), ("email", &["e@example.com"][..])], &["e@example.com"][..])]
#[case::blank_members_stop_the_search(None, &[("email", &["", ""][..]), ("mail", &["m@example.com"][..])], &[][..])]
#[case::blank_members_are_dropped(None, &[("email", &["", "e@example.com", ""][..])], &["e@example.com"][..])]
#[case::names_are_case_sensitive(None, &[("EMAIL", &["e@example.com"][..])], &[][..])]
#[case::last_candidate(None, &[("Email", &["e@example.com"][..])], &["e@example.com"][..])]
fn attribute_values_take_the_first_truthy_candidate(
    #[case] override_name: Option<&str>,
    #[case] present: &[(&str, &[&str])],
    #[case] expected: &[&str],
) {
    let attributes: Vec<VerifiedAttribute> = present
        .iter()
        .map(|(name, values)| attribute(name, values))
        .collect();

    assert_eq!(
        attribute_values(&attributes, override_name, &EMAIL_CANDIDATES),
        expected
    );
}

#[test]
fn identity_maps_every_attribute_family() {
    let mapped = assertion(
        Some("subject-1"),
        vec![
            attribute("email", &["Alice@Example.com"]),
            attribute("givenName", &["Alice"]),
            attribute("sn", &["Liddell"]),
            attribute("roles", &["internal_user", "PROXY_ADMIN", "unknown"]),
            attribute("groups", &["team-a", "", "team-b"]),
        ],
    );

    let identity =
        identity_from_assertion(&mapped, &SamlAttributeOverrides::default(), false).unwrap();

    assert_eq!(identity.id.as_deref(), Some("subject-1"));
    assert_eq!(identity.email.as_deref(), Some("Alice@Example.com"));
    assert_eq!(identity.first_name.as_deref(), Some("Alice"));
    assert_eq!(identity.last_name.as_deref(), Some("Liddell"));
    assert_eq!(identity.display_name.as_deref(), Some("Alice Liddell"));
    assert_eq!(
        identity.team_ids,
        vec!["team-a".to_owned(), "team-b".to_owned()]
    );
    assert_eq!(identity.user_role, Some(UserRole::ProxyAdmin));
    assert_eq!(identity.provider.as_deref(), Some("saml"));
    assert_eq!(identity.picture, None);
    assert_eq!(identity.extra_fields, None);
}

#[test]
fn identity_overrides_win_for_every_family() {
    let mapped = assertion(
        Some("subject-1"),
        vec![
            attribute("email", &["e@example.com"]),
            attribute("corpMail", &["corp@example.com"]),
            attribute("employee", &["E-7"]),
            attribute("given", &["Ann"]),
            attribute("givenName", &["Alice"]),
            attribute("family", &["Lee"]),
            attribute("sn", &["Liddell"]),
            attribute("proxyRole", &["internal_user_viewer"]),
            attribute("role", &["proxy_admin"]),
            attribute("memberOf", &["corp-team"]),
            attribute("teams", &["team-a"]),
        ],
    );
    let names = SamlAttributeOverrides {
        email: Some("corpMail".to_owned()),
        user_id: Some("employee".to_owned()),
        first_name: Some("given".to_owned()),
        last_name: Some("family".to_owned()),
        role: Some("proxyRole".to_owned()),
        team_ids: Some("memberOf".to_owned()),
    };

    let identity = identity_from_assertion(&mapped, &names, true).unwrap();

    assert_eq!(identity.id.as_deref(), Some("E-7"));
    assert_eq!(identity.email.as_deref(), Some("corp@example.com"));
    assert_eq!(identity.display_name.as_deref(), Some("Ann Lee"));
    assert_eq!(identity.team_ids, vec!["corp-team".to_owned()]);
    assert_eq!(identity.user_role, Some(UserRole::InternalUserViewer));
}

#[rstest]
#[case::name_id_with_at(Some("bob@example.com"), &[][..], Some("bob@example.com"), Some("bob@example.com"))]
#[case::name_id_without_at(Some("bob"), &[][..], None, Some("bob"))]
#[case::attribute_beats_name_id(Some("bob@example.com"), &[("mail", &["m@example.com"][..])][..], Some("m@example.com"), Some("bob@example.com"))]
#[case::empty_name_id_falls_to_email(Some(""), &[("mail", &["m@example.com"][..])][..], Some("m@example.com"), Some("m@example.com"))]
#[case::absent_name_id_falls_to_email(None, &[("mail", &["m@example.com"][..])][..], Some("m@example.com"), Some("m@example.com"))]
#[case::user_id_override_without_attribute(Some("bob"), &[("uid", &[""][..])][..], None, Some("bob"))]
#[case::nothing_usable(None, &[][..], None, None)]
#[case::empty_everything(Some(""), &[("email", &[""][..])][..], None, None)]
fn identity_falls_back_from_attributes_to_the_name_id(
    #[case] name_id: Option<&str>,
    #[case] present: &[(&str, &[&str])],
    #[case] email: Option<&str>,
    #[case] user_id: Option<&str>,
) {
    let attributes = present
        .iter()
        .map(|(name, values)| attribute(name, values))
        .collect();
    let mapped = assertion(name_id, attributes);

    let names = SamlAttributeOverrides {
        email: None,
        user_id: Some("uid".to_owned()),
        first_name: None,
        last_name: None,
        role: None,
        team_ids: None,
    };

    let identity = identity_from_assertion(&mapped, &names, false);

    match user_id {
        Some(expected) => {
            let found = identity.unwrap();
            assert_eq!(found.id.as_deref(), Some(expected));
            assert_eq!(found.email.as_deref(), email);
            assert_eq!(found.display_name.as_deref(), email);
        }
        None => assert_eq!(identity.unwrap_err(), SamlAssertionError::MissingSubject),
    }
}

#[rstest]
#[case::no_email_with_domains(Some("bob"), true, Err(SamlAssertionError::MissingEmail))]
#[case::no_email_without_domains(Some("bob"), false, Ok(None))]
#[case::name_id_email_with_domains(Some("bob@example.com"), true, Ok(Some("bob@example.com")))]
#[case::email_check_before_subject(None, true, Err(SamlAssertionError::MissingEmail))]
fn allowed_email_domains_need_an_email(
    #[case] name_id: Option<&str>,
    #[case] email_required: bool,
    #[case] expected: Result<Option<&str>, SamlAssertionError>,
) {
    let mapped = assertion(name_id, Vec::new());

    let identity =
        identity_from_assertion(&mapped, &SamlAttributeOverrides::default(), email_required);

    assert_eq!(
        identity.map(|found| found.email),
        expected.map(|email| email.map(str::to_owned))
    );
}

#[rstest]
#[case::first_only(&[("first_name", &["Ann"][..])][..], Some("Ann"))]
#[case::last_only(&[("lastName", &["Lee"][..])][..], Some("Lee"))]
#[case::neither_uses_the_email(&[("email", &["a@example.com"][..])][..], Some("a@example.com"))]
#[case::nothing(&[][..], None)]
fn display_name_joins_the_present_name_parts(
    #[case] present: &[(&str, &[&str])],
    #[case] expected: Option<&str>,
) {
    let attributes = present
        .iter()
        .map(|(name, values)| attribute(name, values))
        .collect();
    let mapped = assertion(Some("subject-1"), attributes);

    let identity =
        identity_from_assertion(&mapped, &SamlAttributeOverrides::default(), false).unwrap();

    assert_eq!(identity.display_name.as_deref(), expected);
}

#[rstest]
#[case::unknown_only(&["owner", ""][..], None)]
#[case::case_insensitive(&["Internal_User"][..], Some(UserRole::InternalUser))]
#[case::hierarchy(&["internal_user_viewer", "proxy_admin_viewer"][..], Some(UserRole::ProxyAdminViewer))]
#[case::unranked(&["team", "customer"][..], Some(UserRole::Customer))]
fn roles_resolve_to_the_highest_privilege(
    #[case] roles: &[&str],
    #[case] expected: Option<UserRole>,
) {
    let mapped = assertion(Some("subject-1"), vec![attribute("litellm_role", roles)]);

    let identity =
        identity_from_assertion(&mapped, &SamlAttributeOverrides::default(), false).unwrap();

    assert_eq!(identity.user_role, expected);
}

#[rstest]
#[case::last_duplicate_wins(b"SAMLResponse=one&SAMLResponse=two".as_slice(), &[("SAMLResponse", "two")][..])]
#[case::blank_values_are_dropped(b"SAMLResponse=&RelayState&RelayState=x".as_slice(), &[("RelayState", "x")][..])]
#[case::blank_does_not_erase(b"SAMLResponse=one&SAMLResponse=".as_slice(), &[("SAMLResponse", "one")][..])]
#[case::plus_and_percent(b"RelayState=a+b%2Fc&SAMLResponse=PD94%2B".as_slice(), &[("RelayState", "a b/c"), ("SAMLResponse", "PD94+")][..])]
#[case::invalid_utf8_is_replaced(b"RelayState=\xff".as_slice(), &[("RelayState", "\u{fffd}")][..])]
#[case::empty(b"".as_slice(), &[][..])]
fn decode_saml_post_parses_like_parse_qsl(#[case] body: &[u8], #[case] expected: &[(&str, &str)]) {
    let form = decode_saml_post(body).unwrap();

    let pairs: Vec<(&str, &str)> = form
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    assert_eq!(pairs, expected);
}

#[test]
fn decode_saml_post_caps_the_body_at_five_mebibytes() {
    let mut body = b"SAMLResponse=".to_vec();
    body.resize(MAX_POST_BYTES, b'A');

    let at_the_cap = decode_saml_post(&body).unwrap();
    body.push(b'A');

    assert_eq!(
        at_the_cap.get("SAMLResponse").map(String::len),
        Some(MAX_POST_BYTES - 13)
    );
    assert_eq!(
        decode_saml_post(&body).unwrap_err(),
        SamlAssertionError::TooLarge
    );
}

#[rstest]
#[case::plain("PFJlc3BvbnNlLz4=", Some(b"<Response/>".as_slice()))]
#[case::line_wraps("PFJlc3Bv\r\nbnNlLz4=", Some(b"<Response/>".as_slice()))]
#[case::missing_padding("PFJlc3BvbnNlLz4", None)]
#[case::non_ascii("PFJlc3BvbnNlLz4=\u{e9}", None)]
#[case::empty("", Some(b"".as_slice()))]
fn decode_saml_response_reads_base64_like_b64decode(
    #[case] value: &str,
    #[case] expected: Option<&[u8]>,
) {
    let decoded = decode_saml_response(value);

    assert_eq!(decoded.ok().as_deref(), expected);
}

#[test]
fn decode_saml_response_names_the_base64_failure() {
    assert_eq!(
        decode_saml_response("A%%%").unwrap_err(),
        SamlAssertionError::Base64
    );
}

#[rstest]
fn replays_the_saml_assertion_input_corpus(
    #[files("fuzz/corpus/saml_assertion_input/*")] path: PathBuf,
) {
    let bytes = fs::read(path).unwrap();
    let Ok(form) = decode_saml_post(&bytes) else {
        return;
    };
    if let Some(value) = form.get("SAMLResponse")
        && let Ok(xml) = decode_saml_response(value)
    {
        drop(document::parse(&xml));
    }
}
