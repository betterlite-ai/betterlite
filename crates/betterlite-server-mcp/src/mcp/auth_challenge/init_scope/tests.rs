#![cfg(test)]

use rstest::rstest;
use tokio::sync::Barrier;
use tokio::time::{Duration, timeout};

use super::{InitializeOptions, initialize_overrides};
use crate::mcp::auth_challenge::tests::{FakePorts, assert_calls, port_error, scope, server};

#[rstest]
#[case::initialize(true)]
#[case::other(false)]
#[tokio::test]
async fn empty_initialize(#[case] initialize: bool) {
    let mut ports = FakePorts::for_servers(Vec::new());
    ports.fail = Some("refuse");
    let options = InitializeOptions {
        scoped_server_endpoint: true,
        is_initialize: initialize,
    };
    let result = initialize_overrides(&ports, &scope(&[]), options).await;
    if initialize {
        assert_eq!(result, Err(port_error()));
        assert_calls(&ports, &["allowed:", "refuse:test-grant"]);
    } else {
        assert_eq!(result.unwrap(), (None, None));
        assert_calls(&ports, &["allowed:", "merge:test-instructions"]);
    }
}

#[tokio::test]
async fn warm_failures_are_independent() {
    let mut ports = FakePorts::for_servers(Vec::new());
    ports.allowed = vec![server("test-fails", "none"), server("test-ok", "none")];
    ports.barrier = Some(Barrier::new(2));
    let options = InitializeOptions {
        scoped_server_endpoint: true,
        is_initialize: true,
    };
    let query = scope(&[]);
    let result = timeout(
        Duration::from_secs(1),
        initialize_overrides(&ports, &query, options),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result, (Some("test-fails-id\ntest-ok-id".to_owned()), None));
    assert_calls(
        &ports,
        &[
            "allowed:",
            "refuse:test-grant",
            "cache:test-fails-id",
            "cache:test-ok-id",
            "merge:test-instructions",
        ],
    );
}

#[rstest]
#[case::alias(Some("test-alias"), Some("test-configured"), "test-name", "test-alias")]
#[case::server_name(None, Some("test-configured"), "test-name", "test-configured")]
#[case::empty_alias(Some(""), Some("test-configured"), "test-name", "test-configured")]
#[case::name(None, None, "test-name", "test-name")]
#[case::empty_server_name(None, Some(""), "test-name", "test-name")]
#[case::id(Some(""), Some(""), "", "test-one-id")]
#[tokio::test]
async fn scoped_name_precedence(
    #[case] alias: Option<&str>,
    #[case] configured: Option<&str>,
    #[case] name: &str,
    #[case] expected: &str,
) {
    let mut target = server("test-one", "none");
    target.fields.alias = alias.map(str::to_owned);
    target.fields.server_name = configured.map(str::to_owned);
    target.fields.name = name.to_owned();
    let mut ports = FakePorts::for_servers(Vec::new());
    ports.allowed.push(target);
    let options = InitializeOptions {
        scoped_server_endpoint: true,
        is_initialize: false,
    };
    let result = initialize_overrides(&ports, &scope(&[]), options)
        .await
        .unwrap();
    assert_eq!(
        result,
        (Some("test-one-id".to_owned()), Some(expected.to_owned()))
    );
}

#[tokio::test]
async fn unscoped_single_has_no_name() {
    let mut ports = FakePorts::for_servers(Vec::new());
    ports.allowed.push(server("test-one", "none"));
    let options = InitializeOptions {
        scoped_server_endpoint: false,
        is_initialize: true,
    };
    assert_eq!(
        initialize_overrides(&ports, &scope(&[]), options)
            .await
            .unwrap(),
        (Some("test-one-id".to_owned()), None)
    );
}

#[rstest]
#[case::allowed("allowed")]
#[case::merge("merge")]
#[tokio::test]
async fn failures_propagate(#[case] stage: &'static str) {
    let mut ports = FakePorts::for_servers(Vec::new());
    ports.fail = Some(stage);
    let options = InitializeOptions {
        scoped_server_endpoint: false,
        is_initialize: false,
    };
    assert_eq!(
        initialize_overrides(&ports, &scope(&[]), options).await,
        Err(port_error())
    );
}
