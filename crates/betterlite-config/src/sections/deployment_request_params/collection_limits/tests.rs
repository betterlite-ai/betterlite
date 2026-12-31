#![cfg(test)]

use std::fs::{read, read_dir};
use std::io::Error;

use rstest::rstest;
use serde::de::Expected;

use crate::sections::deployment_request_params::collection_limits::{
    CollectionError, Layout, Place, Scan, Tally, check_collections, decoded_len,
};

// a body whose field holds count copies of item, each already JSON text
fn listed(field: &str, item: &str, count: usize) -> String {
    let items = vec![item; count].join(",");
    format!(r#"{{"model":"m","prompt":"hi","{field}":[{items}],"stream":"later"}}"#)
}

fn text(width: usize) -> String {
    format!("\"{}\"", "x".repeat(width))
}

// one scope for provider p with one header n whose value has width bytes, so it charges width + 2
fn scope(width: usize) -> String {
    format!(
        r#"{{"custom_llm_provider":"p","extra_headers":{{"n":{}}}}}"#,
        text(width)
    )
}

// all three collections in one body, each with its own entry count
fn together(drops: usize, allowed: usize, scopes: usize) -> String {
    format!(
        r#"{{"{DROPS}":[{}],"{ALLOWED}":[{}],"{SCOPES}":[{}]}}"#,
        vec![text(1); drops].join(","),
        vec![text(1); allowed].join(","),
        vec![scope(1); scopes].join(",")
    )
}

fn envelope(arguments: &str) -> String {
    format!(r#"{{"arguments":{arguments},"settings":{{}}}}"#)
}

// past serde_json's recursion limit of 128, so only a skipped value gets through it
fn deep() -> String {
    format!("{}{}", "[".repeat(1_000), "]".repeat(1_000))
}

const DROPS: &str = "additional_drop_params";
const ALLOWED: &str = "allowed_openai_params";
const SCOPES: &str = "provider_specific_header";

#[rstest]
#[case::drop_entries(listed(DROPS, "\"x\"", 256), None)]
#[case::too_many_drops(listed(DROPS, "\"x\"", 257), Some(DROPS))]
#[case::drop_bytes(listed(DROPS, &text(65_536), 1), None)]
#[case::too_large_drops(listed(DROPS, &text(65_537), 1), Some(DROPS))]
#[case::allowed_entries(listed(ALLOWED, "\"x\"", 256), None)]
#[case::too_many_allowed(listed(ALLOWED, "\"x\"", 257), Some(ALLOWED))]
#[case::allowed_bytes(listed(ALLOWED, &text(32_768), 2), None)]
#[case::too_large_allowed(listed(ALLOWED, &text(32_769), 2), Some(ALLOWED))]
#[case::decoded_bytes(listed(DROPS, &format!("\"{}\"", "\\u00e9".repeat(32_768)), 1), None)]
#[case::too_many_decoded(listed(DROPS, &format!("\"{}\"", "\\u00e9".repeat(32_769)), 1), Some(DROPS))]
#[case::odd_items_counted(listed(DROPS, "[1,{\"a\":true},null,2.5]", 257), Some(DROPS))]
#[case::scope_entries(listed(SCOPES, &scope(1), 256), None)]
#[case::too_many_scopes(listed(SCOPES, &scope(1), 257), Some(SCOPES))]
#[case::scope_bytes(listed(SCOPES, &scope(65_534), 1), None)]
#[case::too_large_scope(listed(SCOPES, &scope(65_535), 1), Some(SCOPES))]
#[case::repeated_names(listed(SCOPES, &scope(32_766), 2), None)]
#[case::too_large_repeats(listed(SCOPES, &scope(32_767), 2), Some(SCOPES))]
#[case::single_scope(format!(r#"{{"{SCOPES}":{}}}"#, scope(65_534)), None)]
#[case::too_large_single(format!(r#"{{"{SCOPES}":{}}}"#, scope(65_535)), Some(SCOPES))]
#[case::header_names(
    format!(r#"{{"{SCOPES}":{{"extra_headers":{{{}:"",{}:""}}}}}}"#, text(32_768), text(32_769)),
    Some(SCOPES)
)]
#[case::other_scope_fields(
    format!(r#"{{"{SCOPES}":{{"custom_llm_provider":"p","other":{}}}}}"#, text(70_000)),
    None
)]
#[case::after_a_wrong_shape(
    format!(r#"{{"{ALLOWED}":5,"{SCOPES}":"p","{DROPS}":[{}]}}"#, vec![text(1); 257].join(",")),
    Some(DROPS)
)]
#[case::nested_collections(
    format!(
        r#"{{"metadata":{{"{DROPS}":[{}],"{ALLOWED}":[{}],"{SCOPES}":[{}]}}}}"#,
        vec![text(1); 257].join(","),
        vec![text(1); 257].join(","),
        vec![scope(1); 257].join(",")
    ),
    None
)]
#[case::top_level_scope_keys(
    format!(r#"{{"custom_llm_provider":{},"extra_headers":{{{}:""}}}}"#, text(70_000), text(70_000)),
    None
)]
#[case::all_at_their_limits(together(256, 256, 256), None)]
#[case::drops_over_beside_the_others(together(257, 256, 256), Some(DROPS))]
#[case::allowed_over_beside_the_others(together(256, 257, 256), Some(ALLOWED))]
#[case::scopes_over_beside_the_others(together(256, 256, 257), Some(SCOPES))]
#[case::repeated_key(
    format!(r#"{{"{ALLOWED}":[{}],"{ALLOWED}":["x"]}}"#, vec![text(1); 256].join(",")),
    Some(ALLOWED)
)]
#[case::deep_ignored_field(format!(r#"{{"metadata":{},"{DROPS}":[{}]}}"#, deep(), vec![text(1); 257].join(",")), Some(DROPS))]
#[case::entry_before_its_item(format!(r#"{{"{DROPS}":[{},"unterminated"#, vec![text(1); 256].join(",")), Some(DROPS))]
#[case::escaped_header(
    format!(r#"{{"{SCOPES}":{{"custom_llm_provider":"p","extra_headers":{{"n":"{}"}}}}}}"#, "\\u00e9".repeat(32_768)),
    Some(SCOPES)
)]
#[case::null_provider_is_no_text(
    format!(r#"{{"{SCOPES}":{{"custom_llm_provider":null,"extra_headers":{{"n":{}}}}}}}"#, text(65_535)),
    None
)]
#[case::unknown_key(listed("stop", "\"x\"", 300), None)]
#[case::null_list(format!(r#"{{"{DROPS}":null}}"#), None)]
#[case::not_an_object("[1,2]".to_owned(), None)]
#[case::not_json("{\"additional_drop_params\":[".to_owned(), None)]
#[case::empty(String::new(), None)]
#[case::arguments_are_a_body_field(envelope(&listed(DROPS, "\"x\"", 257)), None)]
fn body_collections(#[case] body: String, #[case] rejected: Option<&str>) {
    let outcome = check_collections(body.as_bytes(), Layout::Body);
    let field = outcome
        .err()
        .map(|CollectionError::Oversized { field }| field);
    assert_eq!(field, rejected);
}

#[rstest]
#[case::arguments_at_limit(envelope(&listed(DROPS, "\"x\"", 256)), None)]
#[case::arguments_over(envelope(&listed(SCOPES, &scope(1), 257)), Some(SCOPES))]
#[case::arguments_not_an_object(envelope("[1]"), None)]
#[case::all_arguments_at_their_limits(envelope(&together(256, 256, 256)), None)]
#[case::drops_argument_over(envelope(&together(257, 256, 256)), Some(DROPS))]
#[case::allowed_argument_over(envelope(&together(256, 257, 256)), Some(ALLOWED))]
#[case::scopes_argument_over(envelope(&together(256, 256, 257)), Some(SCOPES))]
#[case::deep_settings_before_arguments(
    format!(r#"{{"settings":{},"arguments":{}}}"#, deep(), listed(DROPS, "\"x\"", 257)),
    Some(DROPS)
)]
#[case::repeated_arguments(
    format!(r#"{{"arguments":{},"arguments":{}}}"#, listed(DROPS, "\"x\"", 200), listed(DROPS, "\"x\"", 57)),
    Some(DROPS)
)]
#[case::escaped_argument(envelope(&listed(ALLOWED, &format!("\"{}\"", "\\u00e9".repeat(32_769)), 1)), Some(ALLOWED))]
fn envelope_collections(#[case] call: String, #[case] rejected: Option<&str>) {
    let outcome = check_collections(call.as_bytes(), Layout::Envelope);
    let field = outcome
        .err()
        .map(|CollectionError::Oversized { field }| field);
    assert_eq!(field, rejected);
}

#[test]
fn scan_expects_any_value() {
    let mut tally = Tally::default();
    let scan = Scan(Place::Body, &mut tally);
    let expected: &dyn Expected = &scan;
    assert_eq!(expected.to_string(), "any JSON value");
}

// each escape counts the UTF-8 bytes it decodes to, and a value that is no string counts its raw bytes
#[rstest]
#[case::plain(r#""ab""#, 2)]
#[case::raw_two_byte("\"\u{e9}\"", 2)]
#[case::short_escape(r#""\n\"""#, 2)]
#[case::ascii_unicode(r#""\u0041\u007f""#, 2)]
#[case::two_byte_unicode(r#""\u0080\u07FF""#, 4)]
#[case::three_byte_unicode(r#""\u0800\ud7ff""#, 6)]
#[case::surrogate_pair(r#""\ud83d\ude00x""#, 5)]
#[case::first_and_last_surrogates(r#""\ud800\udfff""#, 4)]
#[case::past_the_surrogates(r#""\ue000""#, 3)]
#[case::lone_low_surrogate(r#""\udc00""#, 2)]
#[case::not_a_string("[1]", 3)]
#[case::long_text(&text(70_000), 70_000)]
fn decoded_lengths(#[case] raw: &str, #[case] length: usize) {
    assert_eq!(decoded_len(raw), length);
}

#[test]
fn replays_the_text_collections_corpus() {
    read_dir("fuzz/corpus/text_collections")
        .unwrap()
        .try_for_each(|entry_result| {
            let entry = entry_result?;
            let bytes = read(entry.path())?;
            let _body = check_collections(&bytes, Layout::Body);
            let _envelope = check_collections(&bytes, Layout::Envelope);
            Ok::<(), Error>(())
        })
        .unwrap();
}
