#![cfg(test)]
use super::Op;
use betterlite_oracle_helper_api::helper::Helper as _;
use rstest::rstest;

#[rstest]
#[case::unrestricted(r#"{"function":"tool","name":"read","allowed":null}"#, true)]
#[case::empty(r#"{"function":"tool","name":"read","allowed":[]}"#, false)]
#[case::server(r#"{"function":"server","name":"s","allowed":["s"]}"#, true)]
#[case::permission(r#"{"function":"restricts","permission":null}"#, false)]
fn production_predicates(#[case] input: &str, #[case] expected: bool) {
    assert_eq!(
        Op::decode_and_run(&serde_json::from_str(input).unwrap()).unwrap(),
        expected
    );
}
