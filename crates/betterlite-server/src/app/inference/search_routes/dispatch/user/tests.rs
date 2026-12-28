#![cfg(test)]

use betterlite_error::error::ErrorClass;
use betterlite_sdk::call_wrapper::error::plain_error;
use rstest::rstest;

use super::user_error;

#[rstest]
#[case::tool("Search tool 'web' failed to connect")]
#[case::provider("Provider rejected 'web'")]
fn partial_selection_messages_remain_unclassified(#[case] message: &str) {
    let error = user_error(plain_error(message));
    assert!(matches!(error, ErrorClass::Unclassified(_)));
}
