#![cfg(test)]

use std::fs::{read, read_dir};
use std::io::Error;

use rstest::rstest;

use crate::sections::deployment_request_params::collection_limits::{
    Collection, CollectionError, KEY_ROOM, Layout, Place, Scan, check_collections,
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

// all three collections in one body, each with its own entry count and item width
fn together(counts: (usize, usize, usize), widths: (usize, usize, usize)) -> String {
    format!(
        r#"{{"{DROPS}":[{}],"{ALLOWED}":[{}],"{SCOPES}":[{}]}}"#,
        vec![text(widths.0); counts.0].join(","),
        vec![text(widths.1); counts.1].join(","),
        vec![scope(widths.2); counts.2].join(",")
    )
}

const SINGLE: (usize, usize, usize) = (1, 1, 1);
const ENTRIES: (usize, usize, usize) = (256, 256, 256);
// each collection's own 64 KiB, a scope charging two bytes past its header value
const FULL: (usize, usize, usize) = (0x0001_0000, 0x0001_0000, 0xFFFE);

fn envelope(arguments: &str) -> String {
    format!(r#"{{"arguments":{arguments},"settings":{{}}}}"#)
}

// past serde_json's recursion limit of 128, so only a skipped value gets through it
fn deep() -> String {
    format!("{}{}", "[".repeat(1_000), "]".repeat(1_000))
}

// one name past the byte limit once decoded, closed by an escape no decoder accepts
fn bad_after_the_limit() -> String {
    format!("\"{}\\q\"", "\\u00e9".repeat(0x8001))
}

const DROPS: &str = "additional_drop_params";
const ALLOWED: &str = "allowed_openai_params";
const SCOPES: &str = "provider_specific_header";
const POSITIONAL: &str = "positional";

fn refused(outcome: Result<(), CollectionError>) -> Option<&'static str> {
    outcome.err().map(|error| match error {
        CollectionError::Oversized { field } => field,
        CollectionError::Positional => POSITIONAL,
    })
}

#[rstest]
#[case::drop_entries(listed(DROPS, "\"x\"", 256), None)]
#[case::too_many_drops(listed(DROPS, "\"x\"", 257), Some(DROPS))]
#[case::drop_bytes(listed(DROPS, &text(0x0001_0000), 1), None)]
#[case::too_large_drops(listed(DROPS, &text(0x0001_0001), 1), Some(DROPS))]
#[case::allowed_entries(listed(ALLOWED, "\"x\"", 256), None)]
#[case::too_many_allowed(listed(ALLOWED, "\"x\"", 257), Some(ALLOWED))]
#[case::allowed_bytes(listed(ALLOWED, &text(0x8000), 2), None)]
#[case::too_large_allowed(listed(ALLOWED, &text(0x8001), 2), Some(ALLOWED))]
#[case::decoded_bytes(listed(DROPS, &format!("\"{}\"", "\\u00e9".repeat(0x8000)), 1), None)]
#[case::too_many_decoded(listed(DROPS, &format!("\"{}\"", "\\u00e9".repeat(0x8001)), 1), Some(DROPS))]
#[case::odd_items_counted(listed(DROPS, "[1,{\"a\":true},null,2.5]", 257), Some(DROPS))]
#[case::scope_entries(listed(SCOPES, &scope(1), 256), None)]
#[case::too_many_scopes(listed(SCOPES, &scope(1), 257), Some(SCOPES))]
#[case::scope_bytes(listed(SCOPES, &scope(0xFFFE), 1), None)]
#[case::too_large_scope(listed(SCOPES, &scope(0xFFFF), 1), Some(SCOPES))]
#[case::repeated_names(listed(SCOPES, &scope(0x7FFE), 2), None)]
#[case::too_large_repeats(listed(SCOPES, &scope(0x7FFF), 2), Some(SCOPES))]
#[case::single_scope(format!(r#"{{"{SCOPES}":{}}}"#, scope(0xFFFE)), None)]
#[case::too_large_single(format!(r#"{{"{SCOPES}":{}}}"#, scope(0xFFFF)), Some(SCOPES))]
#[case::header_names(
    format!(r#"{{"{SCOPES}":{{"extra_headers":{{{}:"",{}:""}}}}}}"#, text(0x8000), text(0x8001)),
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
#[case::all_at_their_limits(together(ENTRIES, SINGLE), None)]
#[case::drops_over_beside_the_others(together((257, 256, 256), SINGLE), Some(DROPS))]
#[case::allowed_over_beside_the_others(together((256, 257, 256), SINGLE), Some(ALLOWED))]
#[case::scopes_over_beside_the_others(together((256, 256, 257), SINGLE), Some(SCOPES))]
#[case::all_bytes_at_their_limits(together(SINGLE, FULL), None)]
#[case::drop_bytes_over_beside_the_others(together(SINGLE, (0x0001_0001, 0x0001_0000, 0xFFFE)), Some(DROPS))]
#[case::allowed_bytes_over_beside_the_others(together(SINGLE, (0x0001_0000, 0x0001_0001, 0xFFFE)), Some(ALLOWED))]
#[case::scope_bytes_over_beside_the_others(together(SINGLE, (0x0001_0000, 0x0001_0000, 0xFFFF)), Some(SCOPES))]
#[case::repeated_key(
    format!(r#"{{"{ALLOWED}":[{}],"{ALLOWED}":["x"]}}"#, vec![text(1); 256].join(",")),
    Some(ALLOWED)
)]
#[case::deep_ignored_field(format!(r#"{{"metadata":{},"{DROPS}":[{}]}}"#, deep(), vec![text(1); 257].join(",")), Some(DROPS))]
#[case::entry_before_its_item(format!(r#"{{"{DROPS}":[{},"unterminated"#, vec![text(1); 256].join(",")), Some(DROPS))]
#[case::escaped_header(
    format!(r#"{{"{SCOPES}":{{"custom_llm_provider":"p","extra_headers":{{"n":"{}"}}}}}}"#, "\\u00e9".repeat(0x8000)),
    Some(SCOPES)
)]
#[case::null_provider_is_no_text(
    format!(r#"{{"{SCOPES}":{{"custom_llm_provider":null,"extra_headers":{{"n":{}}}}}}}"#, text(0xFFFF)),
    None
)]
#[case::spaced(
    format!("{{ \"{DROPS}\" :\n\t[ {} ]\r}}", vec!["\"x\""; 257].join(" , ")),
    Some(DROPS)
)]
#[case::escaped_key(
    format!(r#"{{"allowed\u005fopenai_params":[{}]}}"#, vec![text(1); 257].join(",")),
    Some(ALLOWED)
)]
#[case::longer_key(
    format!(r#"{{"{SCOPES}x":[{}]}}"#, vec![scope(1); 257].join(",")),
    None
)]
#[case::bad_escape_after_the_limit(listed(ALLOWED, &bad_after_the_limit(), 1), Some(ALLOWED))]
#[case::skipped_strings_hold_brackets(
    format!(r#"{{"stop":"]}}[{{","metadata":{{"a":"}}]"}},"{DROPS}":[{}]}}"#, vec![text(1); 257].join(",")),
    Some(DROPS)
)]
#[case::scalar_scopes(listed(SCOPES, "null", 257), Some(SCOPES))]
#[case::positional_scope(format!(r#"{{"{SCOPES}":["openai",{{"x":"y"}}]}}"#), Some(POSITIONAL))]
#[case::nested_positional_scope(format!(r#"{{"{SCOPES}":[["openai",{{"x":"y"}}]]}}"#), Some(POSITIONAL))]
#[case::positional_body("[[\"x\"],{}]".to_owned(), None)]
#[case::unknown_key(listed("stop", "\"x\"", 300), None)]
#[case::null_list(format!(r#"{{"{DROPS}":null}}"#), None)]
#[case::not_an_object("[1,2]".to_owned(), None)]
#[case::not_json("{\"additional_drop_params\":[".to_owned(), None)]
#[case::empty(String::new(), None)]
#[case::arguments_are_a_body_field(envelope(&listed(DROPS, "\"x\"", 257)), None)]
fn body_collections(#[case] body: String, #[case] rejected: Option<&str>) {
    let outcome = check_collections(body.as_bytes(), Layout::Body);
    assert_eq!(refused(outcome), rejected);
}

#[rstest]
#[case::arguments_at_limit(envelope(&listed(DROPS, "\"x\"", 256)), None)]
#[case::arguments_over(envelope(&listed(SCOPES, &scope(1), 257)), Some(SCOPES))]
#[case::arguments_not_an_object(envelope("[1]"), None)]
#[case::all_arguments_at_their_limits(envelope(&together(ENTRIES, SINGLE)), None)]
#[case::drops_argument_over(envelope(&together((257, 256, 256), SINGLE)), Some(DROPS))]
#[case::allowed_argument_over(envelope(&together((256, 257, 256), SINGLE)), Some(ALLOWED))]
#[case::scopes_argument_over(envelope(&together((256, 256, 257), SINGLE)), Some(SCOPES))]
#[case::all_bytes_at_their_limits(envelope(&together(SINGLE, FULL)), None)]
#[case::drop_bytes_over_beside_the_others(envelope(&together(SINGLE, (0x0001_0001, 0x0001_0000, 0xFFFE))), Some(DROPS))]
#[case::allowed_bytes_over_beside_the_others(envelope(&together(SINGLE, (0x0001_0000, 0x0001_0001, 0xFFFE))), Some(ALLOWED))]
#[case::scope_bytes_over_beside_the_others(envelope(&together(SINGLE, (0x0001_0000, 0x0001_0000, 0xFFFF))), Some(SCOPES))]
#[case::deep_settings_before_arguments(
    format!(r#"{{"settings":{},"arguments":{}}}"#, deep(), listed(DROPS, "\"x\"", 257)),
    Some(DROPS)
)]
#[case::repeated_arguments(
    format!(r#"{{"arguments":{},"arguments":{}}}"#, listed(DROPS, "\"x\"", 200), listed(DROPS, "\"x\"", 57)),
    Some(DROPS)
)]
#[case::escaped_argument(envelope(&listed(ALLOWED, &format!("\"{}\"", "\\u00e9".repeat(0x8001)), 1)), Some(ALLOWED))]
#[case::bad_escape_after_the_limit(envelope(&listed(ALLOWED, &bad_after_the_limit(), 1)), Some(ALLOWED))]
#[case::top_level_names_are_no_arguments(
    format!(r#"{{"{DROPS}":[{}],"arguments":{{}}}}"#, vec![text(1); 257].join(",")),
    None
)]
#[case::lone_surrogate_before_arguments(
    format!(r#"{{"{ALLOWED}":"\udc00","arguments":{}}}"#, listed(DROPS, "\"x\"", 257)),
    Some(DROPS)
)]
#[case::positional_call(format!("[{},{{}}]", listed(DROPS, "\"x\"", 257)), Some(DROPS))]
#[case::positional_settings(format!("[{{}},{}]", listed(DROPS, "\"x\"", 257)), None)]
#[case::positional_call_before_a_bad_timeout(
    format!(r#"[{{"{ALLOWED}":[{}],"timeout":"soon"}},{{}}]"#, vec![text(1); 257].join(",")),
    Some(ALLOWED)
)]
#[case::positional_argument_scope(envelope(&format!(r#"{{"{SCOPES}":["p",{{}}]}}"#)), Some(POSITIONAL))]
#[case::nested_positional_argument_scope(
    envelope(&format!(r#"{{"{SCOPES}":[["p",{{}}]]}}"#)),
    Some(POSITIONAL)
)]
fn envelope_collections(#[case] call: String, #[case] rejected: Option<&str>) {
    let outcome = check_collections(call.as_bytes(), Layout::Envelope);
    assert_eq!(refused(outcome), rejected);
}

// the walk stops on the byte that overflows, so the rest of the request stays unread
#[rstest]
#[case::escaped_suffix(
    format!(r#"{{"{DROPS}":["{}{}"]}}"#, "x".repeat(0x0001_0000), "\\u0041".repeat(1_000)),
    DROPS,
    5_997
)]
#[case::long_last_item(
    format!(r#"{{"{ALLOWED}":[{},{}]}}"#, vec![text(1); 256].join(","), text(1_000)),
    ALLOWED,
    1_003
)]
fn walk_stops_at_the_overflow(#[case] body: String, #[case] field: &str, #[case] unread: usize) {
    let mut scan = Scan {
        bytes: body.as_bytes().iter(),
        used: ((0, 0), (0, 0), (0, 0)),
    };
    assert_eq!(refused(scan.walk(Place::Request)), Some(field));
    assert_eq!(scan.bytes.as_slice().len(), unread);
}

// each escape counts the UTF-8 bytes it decodes to; the text starts past its opening quote
#[rstest]
#[case::plain(r#"ab""#, 2)]
#[case::raw_two_byte("\u{e9}\"", 2)]
#[case::short_escape(r#"\n\"""#, 2)]
#[case::ascii_unicode(r#"\u0041\u007f""#, 2)]
#[case::two_byte_unicode(r#"\u0080\u07FF""#, 4)]
#[case::three_byte_unicode(r#"\u0800\ud7ff""#, 6)]
#[case::surrogate_pair(r#"\ud83d\ude00x""#, 5)]
#[case::first_and_last_surrogates(r#"\ud800\udfff""#, 4)]
#[case::past_the_surrogates(r#"\ue000""#, 3)]
#[case::lone_low_surrogate(r#"\udc00""#, 2)]
#[case::unterminated("ab", 2)]
#[case::escape_at_the_end("\\", 0)]
#[case::stops_at_the_quote(r#"ab"cd""#, 2)]
#[case::long_text(&format!("{}\"", "x".repeat(60_000)), 60_000)]
fn decoded_lengths(#[case] raw: &str, #[case] length: usize) {
    let mut scan = Scan {
        bytes: raw.as_bytes().iter(),
        used: ((0, 0), (0, 0), (0, 0)),
    };
    let kept = scan.string(Some(Collection::Drops), 0).unwrap();
    assert_eq!(scan.used.0, (0, length));
    assert!(kept.is_empty(), "a value kept {kept:?}");
}

// a key keeps one byte past the longest protected key and no more
#[test]
fn keys_keep_a_bounded_prefix() {
    let raw = format!("{}\"", "k".repeat(40));
    let mut scan = Scan {
        bytes: raw.as_bytes().iter(),
        used: ((0, 0), (0, 0), (0, 0)),
    };
    let kept = scan.string(None, KEY_ROOM).unwrap();
    assert_eq!(kept, b"k".repeat(KEY_ROOM));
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
