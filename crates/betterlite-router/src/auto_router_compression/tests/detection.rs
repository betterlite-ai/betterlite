#![cfg(test)]

use rstest::rstest;

use super::active_compression;
use super::tests::callback;

#[rstest]
#[case::headroom("headroom", Some("short"), Some("short"))]
#[case::compresr("compresr", Some("brief"), Some("brief"))]
#[case::typesafe("typesafe", Some("tiny"), Some("tiny"))]
#[case::unrelated("lakera", Some("headroom"), None)]
#[case::unnamed("typesafe", None, None)]
#[case::blank("headroom", Some(""), None)]
fn only_named_compressors(
    #[case] provider: &str,
    #[case] name: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let guard = callback(name, provider);
    assert_eq!(
        active_compression([&guard]),
        expected.into_iter().map(str::to_owned).collect()
    );
}
