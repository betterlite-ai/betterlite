#![cfg(test)]
use crate::loader::{ConfigError, ConfigLoader};
use rstest::rstest;
use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;
use std::time::Duration;
use tempfile::NamedTempFile;
use tracing::subscriber::with_default;

#[test]
fn yaml_keys_remain_unclaimed() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let valid = loader.load("model_list: []").unwrap();
    assert_eq!(valid.sections.mcp_discovery.ttl, Duration::from_secs(60));
    let error = loader.load("mcp_discovery_unknown: {ttl: 10}").unwrap_err();
    assert!(
        matches!(error, ConfigError::Unsupported { paths } if paths == ["mcp_discovery_unknown"])
    );
}

#[rstest]
#[case::absent(None, Duration::from_secs(60))]
#[case::empty(Some(""), Duration::from_secs(60))]
#[case::bad(Some("bad"), Duration::from_secs(60))]
#[case::nan(Some("NaN"), Duration::from_secs(60))]
#[case::infinity(Some("inf"), Duration::from_secs(60))]
#[case::negative(Some("-1"), Duration::from_secs(60))]
#[case::disabled(Some("0"), Duration::ZERO)]
#[case::negative_zero(Some("-0"), Duration::ZERO)]
#[case::scientific(Some("1e2"), Duration::from_secs(100))]
#[case::fraction(Some(" 0.25 "), Duration::from_millis(250))]
#[case::huge(Some("1e100"), Duration::MAX)]
fn ttl_from_environment(#[case] text: Option<&str>, #[case] expected: Duration) {
    let lookup = text
        .map(|value| {
            (
                "LITELLM_MCP_DISCOVERY_CACHE_TTL".to_owned(),
                value.to_owned(),
            )
        })
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    let config = ConfigLoader { lookup }.load("").unwrap();
    assert_eq!(config.sections.mcp_discovery.ttl, expected);
}

#[rstest]
#[case::bad("bad", true)]
#[case::nan("NaN", true)]
#[case::infinity("inf", true)]
#[case::negative("-0.1", true)]
#[case::empty("", false)]
#[case::zero("0", false)]
#[case::positive("0.1", false)]
fn ttl_warning(#[case] text: &str, #[case] warned: bool) {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let lookup = BTreeMap::from([(
        "LITELLM_MCP_DISCOVERY_CACHE_TTL".to_owned(),
        text.to_owned(),
    )]);
    let loader = ConfigLoader { lookup };
    with_default(subscriber, || loader.load("")).unwrap();
    let output = fs::read_to_string(log.path()).unwrap();
    assert_eq!(
        output.contains("Invalid LITELLM_MCP_DISCOVERY_CACHE_TTL; using 60 seconds"),
        warned
    );
}
