#![cfg(test)]

use super::support::{SLOTS, args, environment};
use super::{Options, PromptSecurity};
use reqwest::Client;
use rstest::rstest;

#[rstest]
#[case::absent(None, None, false)]
#[case::empty(Some(""), None, false)]
#[case::true_text(Some("True"), None, true)]
#[case::yes(Some("YES"), None, true)]
#[case::one(Some("1"), None, true)]
#[case::space(Some(" yes "), None, true)]
#[case::no(Some("false"), None, false)]
#[case::also_on(Some("on"), None, true)]
#[case::off(Some("true"), Some(false), false)]
#[case::on(Some("0"), Some(true), true)]
#[case::ignore_bad_env(Some("invalid"), Some(true), true)]
fn flag_precedence(
    #[case] value: Option<&str>,
    #[case] check_tool_results: Option<bool>,
    #[case] expected: bool,
) {
    let mut env = environment();
    if let Some(text) = value {
        env.insert(
            "PROMPT_SECURITY_CHECK_TOOL_RESULTS".to_owned(),
            text.to_owned(),
        );
    }
    let options = Options {
        user: None,
        system_prompt: None,
        check_tool_results,
        file_sanitization_timeout: None,
    };
    let built = PromptSecurity::new(&args(), options, &env, Client::default(), SLOTS).unwrap();
    assert_eq!(built.check_tool_results, expected);
}

#[test]
fn rejects_bad_flag() {
    let mut env = environment();
    env.insert(
        "PROMPT_SECURITY_CHECK_TOOL_RESULTS".to_owned(),
        "invalid".to_owned(),
    );
    let Err(error) =
        PromptSecurity::new(&args(), Options::default(), &env, Client::default(), SLOTS)
    else {
        panic!("invalid environment accepted");
    };
    assert!(
        error
            .to_string()
            .contains("PROMPT_SECURITY_CHECK_TOOL_RESULTS")
    );
}
