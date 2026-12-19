use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::spend::activity::query::decode_activity_query;

fn last_value(bytes: &[u8], name: &'static str) -> Option<String> {
    form_urlencoded::parse(bytes)
        .filter(|(field, _)| *field == name)
        .map(|(_, value)| value.into_owned())
        .last()
}

#[rstest]
fn replays_the_activity_query_corpus(#[files("fuzz/corpus/activity_query/*")] path: PathBuf) {
    let bytes = fs::read(path).expect("corpus seed is readable");
    let decoded = decode_activity_query(&bytes);
    let again = decode_activity_query(&bytes);
    assert_eq!(decoded, again);
    assert_eq!(decoded.start_date, last_value(&bytes, "start_date"));
    assert_eq!(decoded.end_date, last_value(&bytes, "end_date"));
}
