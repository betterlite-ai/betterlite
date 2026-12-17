#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use super::{DatabaseEnvError, apply};
use crate::collector::CollectorBootstrap;

const PINNED: &str = "postgresql://pinned@db/litellm";

fn applied(pairs: &[(&str, &str)]) -> (BTreeMap<String, String>, Result<(), DatabaseEnvError>) {
    let mut environment: BTreeMap<String, String> = pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let bootstrap = CollectorBootstrap::load(&environment, Some("unix:///run/c.sock")).unwrap();
    let result = apply(&bootstrap, &mut environment);
    (environment, result)
}

fn value<'map>(environment: &'map BTreeMap<String, String>, name: &str) -> Option<&'map str> {
    environment.get(name).map(String::as_str)
}

#[test]
fn discrete_fields_become_the_database_url() {
    let (environment, result) = applied(&[
        ("DATABASE_HOST", "db.internal"),
        ("DATABASE_USER", "proxy"),
        ("DATABASE_PASSWORD", "secret"),
        ("DATABASE_NAME", "litellm"),
    ]);
    result.unwrap();
    assert_eq!(
        value(&environment, "DATABASE_URL"),
        Some("postgresql://proxy:secret@db.internal:5432/litellm?max_idle_connection_lifetime=60")
    );
}

#[rstest]
#[case::writer("DATABASE_URL")]
#[case::direct("DIRECT_URL")]
fn disabled_prepared_statements_add_the_pgbouncer_flag(#[case] name: &str) {
    let (environment, result) = applied(&[
        (name, PINNED),
        ("DATABASE_DISABLE_PREPARED_STATEMENTS", "true"),
    ]);
    result.unwrap();
    assert_eq!(
        value(&environment, name),
        Some("postgresql://pinned@db/litellm?pgbouncer=true&max_idle_connection_lifetime=60")
    );
}

#[test]
fn prepared_statements_stay_on_by_default() {
    let (environment, result) = applied(&[("DATABASE_URL", PINNED)]);
    result.unwrap();
    assert_eq!(
        value(&environment, "DATABASE_URL"),
        Some("postgresql://pinned@db/litellm?max_idle_connection_lifetime=60")
    );
}

#[test]
fn a_verifying_libpq_ssl_mode_becomes_prisma_params() {
    let url = "postgresql://pinned@db/litellm?sslmode=verify-full";
    let (environment, result) = applied(&[("DATABASE_URL", url)]);
    result.unwrap();
    assert_eq!(
        value(&environment, "DATABASE_URL"),
        Some(
            "postgresql://pinned@db/litellm?sslmode=require&sslaccept=strict&max_idle_connection_lifetime=60"
        )
    );
}

#[test]
fn an_empty_direct_url_is_left_alone() {
    let (environment, result) = applied(&[("DATABASE_URL", PINNED), ("DIRECT_URL", "")]);
    result.unwrap();
    assert_eq!(value(&environment, "DIRECT_URL"), Some(""));
}

#[test]
fn the_read_replica_shares_the_writer_connection_params() {
    let (environment, result) = applied(&[
        (
            "DATABASE_URL",
            "postgresql://pinned@db/litellm?connection_limit=5",
        ),
        (
            "DATABASE_URL_READ_REPLICA",
            "postgresql://reader@replica/litellm",
        ),
    ]);
    result.unwrap();
    assert_eq!(
        value(&environment, "DATABASE_URL_READ_REPLICA"),
        Some(
            "postgresql://reader@replica/litellm?connection_limit=5&max_idle_connection_lifetime=60"
        )
    );
}

#[test]
fn an_empty_read_replica_is_not_written() {
    let (environment, result) =
        applied(&[("DATABASE_URL", PINNED), ("DATABASE_URL_READ_REPLICA", "")]);
    result.unwrap();
    assert_eq!(value(&environment, "DATABASE_URL_READ_REPLICA"), Some(""));
}

#[test]
fn an_unsupported_scheme_is_refused() {
    let (_, result) = applied(&[("DATABASE_URL", "mysql://pinned@db/litellm")]);
    let error = result.unwrap_err();
    assert!(matches!(error, DatabaseEnvError::Scheme(_)));
}
