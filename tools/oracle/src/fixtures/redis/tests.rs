#![cfg(test)]

use super::{OracleRedis, REDIS_URL_PLACEHOLDER};

#[test]
fn a_started_fixture_answers_ping() {
    let fixture = OracleRedis::start().expect("the fixture starts");
    assert_eq!(fixture.ping().expect("the fixture answers"), "PONG");
}

#[test]
fn two_fixtures_get_distinct_urls_and_do_not_share_data() {
    let (first, second) = OracleRedis::start_pair().expect("both fixtures start");
    assert_ne!(first.url(), second.url());
    first.set("shared-key", "first-value").expect("the write");
    assert_eq!(second.get("shared-key").expect("the read"), None);
    assert_eq!(
        first.get("shared-key").expect("the read").as_deref(),
        Some("first-value")
    );
}

#[test]
fn a_fixture_url_carries_no_credentials() {
    let fixture = OracleRedis::start().expect("the fixture starts");
    let url = fixture.url();
    assert!(url.as_str().starts_with("redis://127.0.0.1:"));
    assert!(url.as_str().ends_with("/0"));
    assert!(!url.as_str().contains('@'));
}

#[test]
fn dropping_a_fixture_stops_serving() {
    let url = {
        let fixture = OracleRedis::start().expect("the fixture starts");
        fixture.url()
    };
    let client = redis::Client::open(url.as_str()).expect("the url parses");
    assert!(client.get_connection().is_err());
}

#[test]
fn substitution_replaces_only_the_typed_placeholder() {
    let fixture = OracleRedis::start().expect("the fixture starts");
    let url = fixture.url();
    let configured = "cache:\n  url: \"{{redis_url}}\"\nother: keep\n";
    let text = url.substitute(configured);
    assert!(text.contains(url.as_str()));
    assert!(text.contains("other: keep"));
    assert!(!text.contains(REDIS_URL_PLACEHOLDER));
    assert_eq!(url.substitute("no placeholder"), "no placeholder");
}

#[test]
fn an_unimplemented_command_is_reported() {
    let fixture = OracleRedis::start().expect("the fixture starts");
    let outcome = redis::cmd("INFO").query::<String>(&mut fixture.connection().expect("connect"));
    assert!(outcome.is_err());
    assert_eq!(fixture.unsupported(), Some("INFO".to_owned()));
}
