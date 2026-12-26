#![cfg(test)]

use betterlite_config::sections::content_filter_records::{BlockedWord, ContentFilterAction};
use rstest::rstest;

use super::check_blocked_words;
use crate::content_filter_guard::build::blocked_word_map;

const BLOCK: ContentFilterAction = ContentFilterAction::Block;
const MASK: ContentFilterAction = ContentFilterAction::Mask;

type Word = (&'static str, ContentFilterAction, Option<&'static str>);

#[rstest]
#[case::first_insertion_beats_text_position(
    &[("beta", MASK, Some("second word")), ("alpha", BLOCK, None)],
    "alpha comes before beta",
    Some(("beta", MASK, Some("second word"))),
)]
#[case::duplicate_keeps_first_position_and_last_value(
    &[("Secret", BLOCK, Some("first")), ("other", BLOCK, None), ("SECRET", MASK, Some("last"))],
    "the other secret",
    Some(("secret", MASK, Some("last"))),
)]
#[case::asterisk_is_literal(
    &[("bad*", BLOCK, None), ("s*t", MASK, None)],
    "a bad word and s*t",
    Some(("s*t", MASK, None)),
)]
#[case::embedded_word(&[("cat", BLOCK, None)], "Concatenate them", Some(("cat", BLOCK, None)))]
#[case::unicode_lowercase(
    &[("\u{dc}ber", MASK, Some("umlaut"))],
    "\u{dc}BER ALLES",
    Some(("\u{fc}ber", MASK, Some("umlaut"))),
)]
#[case::miss(&[("secret", BLOCK, None)], "nothing here", None)]
#[case::empty_table(&[], "anything at all", None)]
fn blocked_lookup_cases(
    #[case] words: &[Word],
    #[case] text: &str,
    #[case] expected: Option<Word>,
) {
    let records = words
        .iter()
        .map(|&(keyword, action, description)| BlockedWord {
            keyword: keyword.to_owned(),
            action,
            description: description.map(str::to_owned),
        })
        .collect::<Vec<_>>();
    let table = blocked_word_map(&records, None).unwrap();
    let found = check_blocked_words(&table, text)
        .map(|matched| (matched.keyword, matched.action, matched.description));
    assert_eq!(found, expected);
}
