#![cfg(test)]

use super::messages::is_sent;
use rstest::rstest;

#[rstest]
#[case::user("user", true)]
#[case::assistant("assistant", true)]
#[case::system("system", true)]
#[case::tool("tool", false)]
#[case::function("function", false)]
#[case::developer("developer", false)]
#[case::case_sensitive("User", false)]
#[case::empty("", false)]
fn roles(#[case] role: &str, #[case] standard: bool) {
    assert_eq!(is_sent(role, false), standard);
    assert!(is_sent(role, true));
}
