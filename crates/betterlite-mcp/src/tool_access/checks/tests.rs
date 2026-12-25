#![cfg(test)]
use super::{server_is_allowed, tool_is_granted};
use rstest::rstest;

#[rstest]
#[case::unrestricted(None, "read", true)]
#[case::empty(Some(vec![]), "read", false)]
#[case::exact(Some(vec!["read"]), "read", true)]
#[case::prefix(Some(vec!["server-read"]), "read", false)]
#[case::case_sensitive(Some(vec!["Read"]), "read", false)]
#[case::wildcard(Some(vec!["*"]), "read", false)]
fn tool_grants(#[case] allowed: Option<Vec<&str>>, #[case] name: &str, #[case] expected: bool) {
    let names = allowed.map(|list| list.into_iter().map(str::to_owned).collect::<Vec<_>>());
    assert_eq!(tool_is_granted(name, names.as_deref()), expected);
}
#[rstest]
#[case::empty(vec![], false)]
#[case::listed(vec!["server"], true)]
#[case::other(vec!["Server"], false)]
fn server_grants(#[case] allowed: Vec<&str>, #[case] expected: bool) {
    let names = allowed.into_iter().map(str::to_owned).collect::<Vec<_>>();
    assert_eq!(server_is_allowed(&names, "server"), expected);
}
