#![cfg(test)]

use rstest::rstest;

use std::sync::{Arc, Mutex, PoisonError};

use chrono::DateTime;

use crate::oauth_identity_binding::IdentityClock;
use crate::oauth_identity_binding::jwks::{IssuerJwks, keys_from_document};
use crate::oauth_identity_binding::tests::support::{
    FakeJsonGet, clock, ec_keys, json, jwks_document, main_binding, rsa_keys,
};
use crate::server_record::MCPOAuthIdentityBinding;

const NOW_SECONDS: i64 = 1_800_000_000;
const DISCOVERY_URL: &str = "https://issuer.example/.well-known/openid-configuration";

fn binding_with(jwks_url: Option<&str>, issuer: &str) -> MCPOAuthIdentityBinding {
    MCPOAuthIdentityBinding {
        issuer: issuer.to_owned(),
        jwks_url: jwks_url.map(str::to_owned),
        ..main_binding()
    }
}

fn clock_at(shared: &Arc<Mutex<i64>>) -> IdentityClock {
    let seconds = Arc::clone(shared);
    Arc::new(move || {
        DateTime::from_timestamp(*seconds.lock().unwrap_or_else(PoisonError::into_inner), 0)
            .unwrap()
    })
}

async fn fetch_every_url(jwks: &IssuerJwks<FakeJsonGet>, seconds: &Arc<Mutex<i64>>, count: u16) {
    for index in 0..count {
        *seconds.lock().unwrap_or_else(PoisonError::into_inner) = NOW_SECONDS + i64::from(index);
        let url = format!("https://issuer.example/{index}");
        jwks.issuer_keys(&binding_with(Some(&url), "https://issuer.example"))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn uses_the_configured_jwks_url() {
    let json_get = FakeJsonGet::scripted(vec![Ok(jwks_document(&rsa_keys()))]);
    let jwks = IssuerJwks::new(json_get.clone(), clock());
    let keys = jwks.issuer_keys(&main_binding()).await.unwrap();
    assert_eq!(keys, rsa_keys());
    assert_eq!(
        json_get.requests(),
        vec!["https://issuer.example/jwks".to_owned()]
    );
}

#[rstest]
#[case::no_trailing_slash("https://issuer.example")]
#[case::one_trailing_slash("https://issuer.example/")]
#[case::three_trailing_slashes("https://issuer.example///")]
#[tokio::test]
async fn discovers_the_jwks_url_from_the_trimmed_issuer(#[case] issuer: &str) {
    let json_get = FakeJsonGet::scripted(vec![
        Ok(json(r#"{"jwks_uri": "https://discovered.example/keys"}"#)),
        Ok(jwks_document(&rsa_keys())),
    ]);
    let jwks = IssuerJwks::new(json_get.clone(), clock());
    let keys = jwks.issuer_keys(&binding_with(None, issuer)).await.unwrap();
    assert_eq!(keys, rsa_keys());
    assert_eq!(
        json_get.requests(),
        vec![
            DISCOVERY_URL.to_owned(),
            "https://discovered.example/keys".to_owned(),
        ]
    );
}

#[tokio::test]
async fn discovers_when_the_configured_url_is_empty() {
    let json_get = FakeJsonGet::scripted(vec![
        Ok(json(r#"{"jwks_uri": "https://issuer.example/jwks"}"#)),
        Ok(jwks_document(&rsa_keys())),
    ]);
    let jwks = IssuerJwks::new(json_get.clone(), clock());
    jwks.issuer_keys(&binding_with(Some(""), "https://issuer.example"))
        .await
        .unwrap();
    assert_eq!(json_get.requests()[0], DISCOVERY_URL);
}

#[rstest]
#[case::empty_object("{}")]
#[case::empty_string_uri(r#"{"jwks_uri": ""}"#)]
#[case::numeric_uri(r#"{"jwks_uri": 5}"#)]
#[case::null_uri(r#"{"jwks_uri": null}"#)]
#[case::array("[]")]
#[case::null("null")]
#[tokio::test]
async fn reports_a_discovery_answer_without_a_jwks_uri(#[case] answer: &str) {
    let json_get = FakeJsonGet::scripted(vec![Ok(json(answer))]);
    let jwks = IssuerJwks::new(json_get, clock());
    let error = jwks
        .issuer_keys(&binding_with(None, "https://issuer.example"))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "OIDC discovery at https://issuer.example/.well-known/openid-configuration returned no jwks_uri"
    );
}

#[tokio::test]
async fn reports_a_fetch_failure() {
    let json_get = FakeJsonGet::scripted(vec![Err("connection refused".to_owned())]);
    let jwks = IssuerJwks::new(json_get, clock());
    let error = jwks.issuer_keys(&main_binding()).await.unwrap_err();
    assert_eq!(error.to_string(), "connection refused");
    let discovery_get = FakeJsonGet::scripted(vec![Err("connection refused".to_owned())]);
    let discovery_jwks = IssuerJwks::new(discovery_get, clock());
    let discovery_error = discovery_jwks
        .issuer_keys(&binding_with(None, "https://issuer.example"))
        .await
        .unwrap_err();
    assert_eq!(discovery_error.to_string(), "connection refused");
}

#[rstest]
#[case::empty_object("{}")]
#[case::numeric_keys(r#"{"keys": 5}"#)]
#[case::null_keys(r#"{"keys": null}"#)]
#[case::array("[]")]
#[case::null("null")]
#[tokio::test]
async fn reports_a_document_without_a_keys_array(#[case] answer: &str) {
    let json_get = FakeJsonGet::scripted(vec![Ok(json(answer))]);
    let jwks = IssuerJwks::new(json_get, clock());
    let error = jwks.issuer_keys(&main_binding()).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "JWKS document at https://issuer.example/jwks has no 'keys' array"
    );
}

#[tokio::test]
async fn accepts_an_empty_keys_array() {
    let json_get = FakeJsonGet::scripted(vec![Ok(json(r#"{"keys": []}"#))]);
    let jwks = IssuerJwks::new(json_get, clock());
    let keys = jwks.issuer_keys(&main_binding()).await.unwrap();
    assert_eq!(keys, Vec::new());
}

#[tokio::test]
async fn caches_the_document_for_an_hour() {
    let seconds = Arc::new(Mutex::new(NOW_SECONDS));
    let json_get = FakeJsonGet::scripted(vec![
        Ok(jwks_document(&rsa_keys())),
        Ok(jwks_document(&ec_keys())),
    ]);
    let jwks = IssuerJwks::new(json_get.clone(), clock_at(&seconds));
    let binding = main_binding();
    assert_eq!(jwks.issuer_keys(&binding).await.unwrap(), rsa_keys());
    *seconds.lock().unwrap_or_else(PoisonError::into_inner) = NOW_SECONDS + 3600;
    assert_eq!(jwks.issuer_keys(&binding).await.unwrap(), rsa_keys());
    assert_eq!(json_get.requests().len(), 1);
    *seconds.lock().unwrap_or_else(PoisonError::into_inner) = NOW_SECONDS + 3601;
    assert_eq!(jwks.issuer_keys(&binding).await.unwrap(), ec_keys());
    assert_eq!(json_get.requests().len(), 2);
}

#[tokio::test]
async fn keeps_an_entry_that_expires_exactly_now() {
    let seconds = Arc::new(Mutex::new(NOW_SECONDS));
    let json_get = FakeJsonGet::scripted(vec![
        Ok(jwks_document(&rsa_keys())),
        Ok(jwks_document(&ec_keys())),
        Ok(jwks_document(&ec_keys())),
    ]);
    let jwks = IssuerJwks::new(json_get.clone(), clock_at(&seconds));
    let first = binding_with(Some("https://issuer.example/a"), "https://issuer.example");
    let second = binding_with(Some("https://issuer.example/b"), "https://issuer.example");
    assert_eq!(jwks.issuer_keys(&first).await.unwrap(), rsa_keys());
    *seconds.lock().unwrap_or_else(PoisonError::into_inner) = NOW_SECONDS + 3600;
    assert_eq!(jwks.issuer_keys(&second).await.unwrap(), ec_keys());
    assert_eq!(jwks.issuer_keys(&first).await.unwrap(), rsa_keys());
    assert_eq!(jwks.issuer_keys(&first).await.unwrap(), rsa_keys());
    assert_eq!(json_get.requests().len(), 2);
}

#[tokio::test]
async fn caps_the_cache_at_the_in_memory_cache_limit() {
    let seconds = Arc::new(Mutex::new(NOW_SECONDS));
    let replies = (0..251_u16)
        .map(|_| Ok(jwks_document(&rsa_keys())))
        .collect();
    let json_get = FakeJsonGet::scripted(replies);
    let jwks = IssuerJwks::new(json_get.clone(), clock_at(&seconds));
    fetch_every_url(&jwks, &seconds, 250).await;
    let cached = jwks
        .cached
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .len();
    assert_eq!(cached, 200);
    jwks.issuer_keys(&binding_with(
        Some("https://issuer.example/249"),
        "https://issuer.example",
    ))
    .await
    .unwrap();
    assert_eq!(json_get.requests().len(), 250);
    jwks.issuer_keys(&binding_with(
        Some("https://issuer.example/0"),
        "https://issuer.example",
    ))
    .await
    .unwrap();
    assert_eq!(json_get.requests().len(), 251);
}

#[tokio::test]
async fn does_not_cache_a_document_without_keys() {
    let json_get = FakeJsonGet::scripted(vec![Ok(json("{}")), Ok(jwks_document(&rsa_keys()))]);
    let jwks = IssuerJwks::new(json_get.clone(), clock());
    let binding = main_binding();
    let error = jwks.issuer_keys(&binding).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "JWKS document at https://issuer.example/jwks has no 'keys' array"
    );
    assert_eq!(jwks.issuer_keys(&binding).await.unwrap(), rsa_keys());
    assert_eq!(json_get.requests().len(), 2);
}

#[tokio::test]
async fn fetches_discovery_on_every_call() {
    let json_get = FakeJsonGet::scripted(vec![
        Ok(json(r#"{"jwks_uri": "https://issuer.example/jwks"}"#)),
        Ok(jwks_document(&rsa_keys())),
        Ok(json(r#"{"jwks_uri": "https://issuer.example/jwks"}"#)),
    ]);
    let jwks = IssuerJwks::new(json_get.clone(), clock());
    let binding = binding_with(None, "https://issuer.example");
    assert_eq!(jwks.issuer_keys(&binding).await.unwrap(), rsa_keys());
    assert_eq!(jwks.issuer_keys(&binding).await.unwrap(), rsa_keys());
    assert_eq!(
        json_get.requests(),
        vec![
            DISCOVERY_URL.to_owned(),
            "https://issuer.example/jwks".to_owned(),
            DISCOVERY_URL.to_owned(),
        ]
    );
}

#[rstest]
#[case::empty_object("{}")]
#[case::null_keys(r#"{"keys": null}"#)]
#[case::object_keys(r#"{"keys": {}}"#)]
#[case::array("[]")]
#[case::null("null")]
#[test]
fn keys_from_document_reads_the_keys_array(#[case] document: &str) {
    assert_eq!(
        keys_from_document(&json(r#"{"keys": []}"#), "u").unwrap(),
        Vec::new()
    );
    let keys = keys_from_document(&jwks_document(&rsa_keys()), "u").unwrap();
    assert_eq!(keys, rsa_keys());
    let error = keys_from_document(&json(document), "https://issuer.example/jwks").unwrap_err();
    assert_eq!(
        error.to_string(),
        "JWKS document at https://issuer.example/jwks has no 'keys' array"
    );
}
