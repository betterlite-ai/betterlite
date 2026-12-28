#![cfg(test)]

use betterlite_sdk::call_wrapper::error::plain_error;
use rstest::rstest;

use super::selection_failure;

#[rstest]
#[case::tool("Search tool 'web' failed to connect")]
#[case::provider("Provider rejected 'web'")]
fn partial_selection_messages_remain_unclassified(#[case] message: &str) {
    let error = plain_error(message);
    assert!(!selection_failure(&error));
}
