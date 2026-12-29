use std::str;

use rstest::rstest;

use crate::logging_pre_post::masking::mask_api_base;

#[rstest]
#[case::access_token("https://h/?access_token=abcd", "https://h/?access_token=*****")]
#[case::mixed_case_key("https://h/?Key=abcd", "https://h/?Key=*****")]
#[case::short_key("https://h/?key=a", "https://h/?key=*****")]
#[case::four_character_key("https://h/?key=abcd", "https://h/?key=*****")]
#[case::long_key("https://h/v1?key=abcdef1234", "https://h/v1?key=*****")]
#[case::api_key("https://h/?api_key=abcd", "https://h/?api_key=*****")]
#[case::apikey("https://h/?apikey=abcd", "https://h/?apikey=*****")]
#[case::token("https://h/?token=abcd", "https://h/?token=*****")]
#[case::sig("https://h/?sig=abcd", "https://h/?sig=*****")]
#[case::signature("https://h/?signature=abcd", "https://h/?signature=*****")]
#[case::password("https://h/?password=abcd", "https://h/?password=*****")]
#[case::secret("https://h/?secret=abcd", "https://h/?secret=*****")]
#[case::auth("https://h/?auth=abcd", "https://h/?auth=*****")]
#[case::authorization("https://h/?authorization=abcd", "https://h/?authorization=*****")]
#[case::cookie("https://h/?cookie=abcd", "https://h/?cookie=*****")]
#[case::credential("https://h/?credential=abcd", "https://h/?credential=*****")]
#[case::credentials("https://h/?credentials=abcd", "https://h/?credentials=*****")]
#[case::access("https://h/?access=abcd", "https://h/?access=*****")]
#[case::private("https://h/?private=abcd", "https://h/?private=*****")]
#[case::certificate("https://h/?certificate=abcd", "https://h/?certificate=*****")]
#[case::fingerprint("https://h/?fingerprint=abcd", "https://h/?fingerprint=*****")]
#[case::tenancy("https://h/?tenancy=abcd", "https://h/?tenancy=*****")]
#[case::client_secret("https://h/?client_secret=abcd", "https://h/?client_secret=*****")]
#[case::vertex_credentials(
    "https://h/?vertex_credentials=abcd",
    "https://h/?vertex_credentials=*****"
)]
#[case::signed_request("https://h/?X-Amz-Signature=abcd", "https://h/?X-Amz-Signature=*****")]
#[case::hyphenated_key("https://h/?Api-Key=abcd", "https://h/?Api-Key=*****")]
#[case::encoded_name("https://h/?access%5Ftoken=abcd", "https://h/?access%5Ftoken=*****")]
#[case::username_password("https://user:password@host/v1", "https://host/v1")]
#[case::username_only("https://user@host/v1", "https://host/v1")]
#[case::encoded_userinfo(
    "https://us%40er:p%3Ass@Host:8443/v1?key=abcd",
    "https://Host:8443/v1?key=*****"
)]
#[case::signed_base(
    "https://user:password@host/v1?Signature=abcd",
    "https://host/v1?Signature=*****"
)]
#[case::relative_authority("//user:pass@[::1]:8080", "//[::1]:8080")]
#[case::last_at_in_authority("https://u:p@ss@host/@path", "https://host/@path")]
#[case::extra_slash("HTTPS:///user:password@host/v1", "HTTPS:///host/v1")]
#[case::backslashes(r"http:\\user:password@host\@v1", r"http:\\host\@v1")]
#[case::without_slashes("https:u=a:pass@host", "https:host")]
#[case::websocket("ws:/user@host/v1", "ws:/host/v1")]
#[case::secure_websocket("wss:user@host/v1", "wss:host/v1")]
#[case::ftp("ftp:///user@host/v1", "ftp:///host/v1")]
#[case::custom_scheme("custom://user:password@host", "custom://host")]
#[case::newline_before_key(
    "https://h/v1?\nkey=abcdef1234&region=eu",
    "https://h/v1?\nkey=*****&region=eu"
)]
#[case::ignored_inside_escape(
    "https://h/?ac\tcess%5\rFtoken=abcd&r\negion=eu",
    "https://h/?ac\tcess%5\rFtoken=*****&r\negion=eu"
)]
#[case::split_slashes("https:/\n/user@host/v1", "https:/\n/host/v1")]
#[case::split_scheme("ht\ttps:\ruser@host/v1", "ht\ttps:\rhost/v1")]
#[case::split_custom_slashes("custom:\t/\r/user@host", "custom:\t/\r/host")]
#[case::custom_backslash(r"custom://key=abc\def@host/v1", "custom://host/v1")]
#[case::bare_with_query("key=abcdef&next=/v1?region=eu", "key=*****&next=/v1?region=eu")]
#[case::bare_question_mark("token=abc?def", "token=*****")]
#[case::relative_query("a=b?key=abcd", "a=b?key=*****")]
#[case::bare_second_key("region=eu&key=abc?def", "region=eu&key=*****")]
#[case::leading_space(" https:user@host/v1", " https:host/v1")]
#[case::leading_control("\u{1f}https:user@host", "\u{1f}https:host")]
#[case::bare_and_query_credentials(
    "key=abcdef&next=/v1?Signature=123456&region=eu",
    "key=*****&next=/v1?Signature=*****&region=eu"
)]
#[case::adjacent_credentials(
    "token=abc?%53ig=def&api_key=ghi#part",
    "token=*****?%53ig=*****&api_key=*****#part"
)]
#[case::question_in_bare_value("key=abc?def&sig=ghi", "key=*****&sig=*****")]
#[case::flag_before_credential("https://h/?flag&sig=abc", "https://h/?flag&sig=*****")]
#[case::later_query_after_bare_value(
    "key=abc?def&next=/v1?Signature=123456&region=eu",
    "key=*****&next=/v1?Signature=*****&region=eu"
)]
#[case::later_query_in_same_field("key=abc?def?%73ig=ghi&region=eu", "key=*****&region=eu")]
#[case::multiple_bare_queries(
    "key=a?b&next=/v1?token=c?d&last=/v2?sig=e#part",
    "key=*****&next=/v1?token=*****&last=/v2?sig=*****#part"
)]
#[case::question_in_url_value("https://h/?token=abc?def=ghi", "https://h/?token=*****")]
#[case::question_in_query_key("a=b?key=abc?def=ghi&region=eu", "a=b?key=*****&region=eu")]
#[case::later_query_fields(
    "a=b?key=abc?def=ghi&token=x?sig=y&next=/v1?Signature=z?tag=1&region=eu#part",
    "a=b?key=*****&token=*****&next=/v1?Signature=*****&region=eu#part"
)]
#[case::encoded_query_value(
    "next=/v1?access%5ftoken=a?sig=b?c=d&tag=%2f",
    "next=/v1?access%5ftoken=*****&tag=%2f"
)]
#[case::bare_assignment_in_secret("key=abc?def=ghi&region=eu", "key=*****&region=eu")]
#[case::safe_query_then_credential("a=b?region=eu&key=abc?sig=ghi", "a=b?region=eu&key=*****")]
#[case::url_value_with_signature("https://h/?key=a?sig=b", "https://h/?key=*****")]
#[case::later_bare_query(
    "key=abc?def=ghi&next=/v1?token=x?part=y&region=eu",
    "key=*****&next=/v1?token=*****&region=eu"
)]
#[case::question_in_url_name("https://h/?token_?tag=abc", "https://h/?token_?tag=*****")]
#[case::question_in_query_name("a=b?token_?tag=abc", "a=b?token_?tag=*****")]
#[case::question_in_nested_name(
    "key=abc?def&next=/v1?token_?tag=abcd&region=eu",
    "key=*****&next=/v1?token_?tag=*****&region=eu"
)]
#[case::question_after_bare_key("key=abc?token_?tag=abcd", "key=*****?token_?tag=*****")]
#[case::query_after_flag(
    "a=b&next?access_token=abc?def=ghi&flag",
    "a=b&next?access_token=*****&flag"
)]
#[case::bare_suffix_with_assignment("key=abc?def=ghi?sig=jkl&region=eu", "key=*****&region=eu")]
#[case::nested_name_and_value(
    "key=abc?token_?tag=abcd?sig=efgh&region=eu",
    "key=*****?token_?tag=*****&region=eu"
)]
#[case::nested_cost_override(
    "key=abc?def&next=/v1?input_cost_?per_token=1&region=eu",
    "key=*****&next=/v1?input_cost_?per_token=1&region=eu"
)]
#[case::nested_redirect(
    "https://h/?next=/v1?redirect=/v2?Signature=abcd&region=eu",
    "https://h/?next=/v1?redirect=/v2?Signature=*****&region=eu"
)]
#[case::redirect_after_bare_key(
    "key=abc?def=ghi?sig=jkl&next=/v1?redirect=/v2?token_?tag=abcd?key=hidden&region=eu",
    "key=*****&next=/v1?redirect=/v2?token_?tag=*****&region=eu"
)]
#[case::encoded_redirect_name(
    "https://h/?next=/a?redirect=/b?return=/c?%53ignature=a%26b&sig=xyz#part",
    "https://h/?next=/a?redirect=/b?return=/c?%53ignature=*****&sig=*****#part"
)]
fn redacts_credentials(#[case] api_base: &str, #[case] expected: &str) {
    assert_eq!(mask_api_base(api_base), expected);
}

#[test]
fn masks_deeply_nested_query() {
    let redirects = "next=/v1?".repeat(0x4000);
    let base = format!("https://h/?{redirects}Signature=abcd&region=eu");
    assert_eq!(
        mask_api_base(&base),
        format!("https://h/?{redirects}Signature=*****&region=eu")
    );
}

#[rstest]
#[case::clean_base("https://api.example.com/v1", "https://api.example.com/v1")]
#[case::empty("", "")]
#[case::max_tokens("https://h/?max_tokens=42", "https://h/?max_tokens=42")]
#[case::monkey("https://h/?monkey=yes", "https://h/?monkey=yes")]
#[case::cost_override(
    "https://h/?input_cost_per_token=1",
    "https://h/?input_cost_per_token=1"
)]
#[case::cost_override_with_question(
    "https://h/?input_cost_?per_token=1",
    "https://h/?input_cost_?per_token=1"
)]
#[case::repeated_key("https://h/?key=a&key=bcdefg", "https://h/?key=*****&key=*****")]
#[case::mixed_query(
    "https://h/?key=a&region=eu&KEY=b&sig=c%26d",
    "https://h/?key=*****&region=eu&KEY=*****&sig=*****"
)]
#[case::invalid_base("invalid?key=abcd", "invalid?key=*****")]
#[case::bare_unicode("key=\u{e9}\u{20ac}", "key=*****")]
#[case::empty_value_and_flags("https://h/?key=&flag&&key&", "https://h/?key=*****&flag&&key&")]
#[case::original_spelling(
    "HTTPS://Host:443/a%2fb/@v1?region=a+b%20c&%4Bey=a=b&tag=%2f#part?x=1",
    "HTTPS://Host:443/a%2fb/@v1?region=a+b%20c&%4Bey=*****&tag=%2f#part?x=1"
)]
#[case::outside_query(
    "https://h/key=path&token=ok#?key=fragment",
    "https://h/key=path&token=ok#?key=fragment"
)]
#[case::relative_path("models//name@version", "models//name@version")]
#[case::encoded_newline("https://h/?%0Akey=abc", "https://h/?%0Akey=abc")]
#[case::path_backslash(r"https://host\name@v1", r"https://host\name@v1")]
#[case::file_path(r"file://host\name@v1", r"file://host\name@v1")]
#[case::redirect_cost_override(
    "https://h/?next=/v1?redirect=/v2?input_cost_?per_token=1&region=eu",
    "https://h/?next=/v1?redirect=/v2?input_cost_?per_token=1&region=eu"
)]
fn logging_pre_post_behavior_tests_behavior(#[case] api_base: &str, #[case] expected: &str) {
    assert_eq!(mask_api_base(api_base), expected);
}

#[rstest]
fn replays_the_mask_api_base_corpus(
    #[files("fuzz/corpus/mask_api_base/*")]
    #[mode = bytes]
    bytes: &[u8],
) {
    if let Ok(base) = str::from_utf8(bytes) {
        let masked = mask_api_base(base);
        assert!(!masked.contains("corpus-secret"));
    }
}
