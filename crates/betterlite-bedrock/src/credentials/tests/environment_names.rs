#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::sections::bedrock_settings::AwsSettings;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::support::{Fixture, Reply, Transport};

const TARGET: &str = "arn:aws:iam::123456789012:role/TargetRole";

const DENIED_IDENTITY: Reply = Reply::Error {
    status: 403,
    code: "AccessDenied",
    message: "the fixture identity call is denied",
};

fn reply(access: &'static str) -> Reply {
    Reply::Credentials {
        access,
        secret: "role-secret",
        token: "role-token",
        expiration: "2026-01-01T01:00:00Z",
    }
}

#[derive(Debug, Clone, Copy)]
enum Scenario {
    Role,
    WebIdentity,
    Profile,
    Region,
    ExplicitWins,
    EmptyValue,
}

#[rstest]
#[case::role(Scenario::Role)]
#[case::web_identity(Scenario::WebIdentity)]
#[case::profile(Scenario::Profile)]
#[case::region(Scenario::Region)]
#[case::explicit_wins(Scenario::ExplicitWins)]
#[case::empty_value(Scenario::EmptyValue)]
fn environment_names_reach_the_resolver(#[case] scenario: Scenario) {
    match scenario {
        Scenario::Role => role_environment_reaches_the_assume_role_call(),
        Scenario::WebIdentity => web_identity_environment_reaches_the_sts_call(),
        Scenario::Profile => profile_environment_reads_the_credentials_file(),
        Scenario::Region => region_environment_resolves_the_static_keys(),
        Scenario::ExplicitWins => literal_settings_beat_the_environment(),
        Scenario::EmptyValue => an_empty_environment_value_stays_set(),
    }
}

fn role_environment_reaches_the_assume_role_call() {
    let environment = [
        ("AWS_ACCESS_KEY_ID", "env-access"),
        ("AWS_SECRET_ACCESS_KEY", "env-secret"),
        ("AWS_ROLE_NAME", TARGET),
        ("AWS_SESSION_NAME", "env-session"),
        ("AWS_EXTERNAL_ID", "env-external"),
        ("AWS_EC2_METADATA_DISABLED", "true"),
    ];
    let transport = Transport::with(&[
        ("GetCallerIdentity", vec![DENIED_IDENTITY]),
        ("AssumeRole", vec![reply("ASIAROLE")]),
    ]);
    let fixture = Fixture::new(&environment, &[], &transport, None);
    let resolved = fixture
        .runtime
        .block_on(
            fixture
                .resolver()
                .get_credentials(&AwsSettings::default(), None),
        )
        .unwrap();
    assert_eq!(resolved.access_key_id.expose_secret(), "ASIAROLE");
    let calls = transport.record.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].value("RoleSessionName"), "env-session");
    assert_eq!(calls[1].value("ExternalId"), "env-external");
}

fn web_identity_environment_reaches_the_sts_call() {
    let environment = [
        ("AWS_ROLE_NAME", TARGET),
        ("AWS_SESSION_NAME", "env-session"),
        ("AWS_WEB_IDENTITY_TOKEN", "env-web-token"),
        ("AWS_EC2_METADATA_DISABLED", "true"),
    ];
    let transport = Transport::with(&[("AssumeRoleWithWebIdentity", vec![reply("ASIAWEB")])]);
    let fixture = Fixture::new(&environment, &[], &transport, Some("resolved-token"));
    let resolved = fixture
        .runtime
        .block_on(
            fixture
                .resolver()
                .get_credentials(&AwsSettings::default(), None),
        )
        .unwrap();
    assert_eq!(resolved.access_key_id.expose_secret(), "ASIAWEB");
    let calls = transport.record.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].action, "AssumeRoleWithWebIdentity");
    assert_eq!(calls[0].value("RoleArn"), TARGET);
    assert_eq!(calls[0].value("RoleSessionName"), "env-session");
}

fn profile_environment_reads_the_credentials_file() {
    let environment = [
        ("AWS_PROFILE_NAME", "named"),
        ("AWS_ACCESS_KEY_ID", "env-access"),
        ("AWS_SECRET_ACCESS_KEY", "env-secret"),
        ("AWS_SHARED_CREDENTIALS_FILE", "/credentials"),
        ("AWS_CONFIG_FILE", "/config"),
        ("AWS_EC2_METADATA_DISABLED", "true"),
    ];
    let files = [
        (
            "/credentials",
            "[named]\naws_access_key_id = profile\naws_secret_access_key = private\n",
        ),
        ("/config", ""),
    ];
    let fixture = Fixture::new(&environment, &files, &Transport::with(&[]), None);
    let resolved = fixture
        .runtime
        .block_on(
            fixture
                .resolver()
                .get_credentials(&AwsSettings::default(), None),
        )
        .unwrap();
    assert_eq!(resolved.access_key_id.expose_secret(), "profile");
    assert_eq!(resolved.secret_access_key.expose_secret(), "private");
    assert!(resolved.session_token.is_none());
}

fn region_environment_resolves_the_static_keys() {
    let environment = [
        ("AWS_ACCESS_KEY_ID", "env-access"),
        ("AWS_SECRET_ACCESS_KEY", "env-secret"),
        ("AWS_REGION_NAME", "eu-north-1"),
        ("AWS_EC2_METADATA_DISABLED", "true"),
    ];
    let fixture = Fixture::new(&environment, &[], &Transport::with(&[]), None);
    let resolved = fixture
        .runtime
        .block_on(
            fixture
                .resolver()
                .resolve_credentials(&AwsSettings::default(), None),
        )
        .unwrap();
    assert_eq!(resolved.access_key_id.expose_secret(), "env-access");
    assert_eq!(resolved.secret_access_key.expose_secret(), "env-secret");
    assert!(resolved.session_token.is_none());
}

fn literal_settings_beat_the_environment() {
    let environment = [
        ("AWS_ACCESS_KEY_ID", "env-access"),
        ("AWS_SECRET_ACCESS_KEY", "env-secret"),
        ("AWS_ROLE_NAME", "env-role"),
        ("AWS_SESSION_NAME", "env-session"),
        ("AWS_EC2_METADATA_DISABLED", "true"),
    ];
    let transport = Transport::with(&[
        ("GetCallerIdentity", vec![DENIED_IDENTITY]),
        ("AssumeRole", vec![reply("ASIALITERAL")]),
    ]);
    let fixture = Fixture::new(&environment, &[], &transport, None);
    let settings = AwsSettings {
        access_key_id: None,
        secret_access_key: None,
        session_token: None,
        region_name: None,
        session_name: None,
        profile_name: None,
        role_name: Some(TARGET.to_owned()),
        web_identity_token: None,
        sts_endpoint: None,
        external_id: None,
        session_tags: None,
        role_arn: None,
        web_identity_token_file: None,
        bearer_token: None,
    };
    let resolved = fixture
        .runtime
        .block_on(fixture.resolver().get_credentials(&settings, None))
        .unwrap();
    assert_eq!(resolved.access_key_id.expose_secret(), "ASIALITERAL");
    let calls = transport.record.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].value("RoleArn"), TARGET);
}

fn an_empty_environment_value_stays_set() {
    let environment = BTreeMap::from([("AWS_ROLE_NAME".to_owned(), String::new())]);
    let filled = AwsSettings::default().with_environment(&environment);
    assert_eq!(filled.role_name.as_deref(), Some(""));
}
